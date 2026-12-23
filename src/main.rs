mod listener;

use std::{
    env,
    io::{Read, Write},
    net::{Ipv4Addr, TcpStream},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, bail, ensure};
use lancedb_textq::AppBuilder;
use tokio::{
    net::TcpListener,
    signal,
    sync::Notify,
    time::{Instant, timeout_at},
};
use tracing_subscriber::EnvFilter;

use self::listener::Impatient;

/// Searches allocate from many threads at once, which slows down the allocator of glibc.
#[cfg(all(feature = "jemalloc", target_os = "linux", target_env = "gnu"))]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// How long a client may accept no data of its response. Shorter than the default grace
/// period, so that such a client does not delay a shutdown until its end.
const STALL_LIMIT: Duration = Duration::from_secs(20);
/// Any longer period is a mistake, and an extreme one would overflow the clock.
const MAX_GRACE: u64 = 24 * 60 * 60;

fn number<T: std::str::FromStr>(name: &str, default: T) -> anyhow::Result<T> {
    match env::var(name) {
        Ok(value) if !value.is_empty() => match value.parse() {
            Ok(value) => Ok(value),
            Err(_) => bail!("invalid {name}"),
        },
        Ok(_) | Err(env::VarError::NotPresent) => Ok(default),
        Err(_) => bail!("invalid {name}"),
    }
}

fn main() -> anyhow::Result<()> {
    let mut args = env::args().skip(1);
    match (args.next().as_deref(), args.next()) {
        (None, _) => runtime()?.block_on(serve()),
        (Some("healthcheck"), None) => healthcheck(),
        _ => bail!("usage: lancedb-textq [healthcheck]"),
    }
}

/// The runtime image has no shell or HTTP client, so the server checks itself.
fn healthcheck() -> anyhow::Result<()> {
    let limit = Duration::from_secs(3);
    let address = (Ipv4Addr::LOCALHOST, number("PORT", 8080)?).into();
    let mut stream = TcpStream::connect_timeout(&address, limit).context("server unreachable")?;
    stream.set_read_timeout(Some(limit))?;
    stream.set_write_timeout(Some(limit))?;
    stream.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    let mut status = [0; 12];
    stream.read_exact(&mut status).context("no response")?;
    ensure!(&status == b"HTTP/1.1 200", "server is unhealthy");
    Ok(())
}

/// Planning a long query recurses deeply, most of all in a debug build. The memory is only
/// reserved until a thread uses it.
const THREAD_STACK: usize = 8 << 20;

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .thread_stack_size(THREAD_STACK)
        .enable_all()
        .build()
}

/// An empty variable means unset, as for every other setting. As a filter it would hide
/// everything except errors.
fn log_filter(rules: Option<String>) -> EnvFilter {
    rules
        .filter(|rules| !rules.trim().is_empty())
        .and_then(|rules| EnvFilter::try_new(rules).ok())
        .unwrap_or_else(|| "lancedb_textq=info".into())
}

async fn serve() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(log_filter(env::var(EnvFilter::DEFAULT_ENV).ok()))
        .init();
    let port: u16 = number("PORT", 8080)?;
    let grace = number("TEXTQ_SHUTDOWN_TIMEOUT_SECONDS", 25)?;
    ensure!(
        grace <= MAX_GRACE,
        "TEXTQ_SHUTDOWN_TIMEOUT_SECONDS must be at most {MAX_GRACE}"
    );
    let grace = Duration::from_secs(grace);
    // Opening indexes can take a while. As the first process of a container, the server would
    // miss a signal that arrives before it listens for one.
    let mut shutdown = std::pin::pin!(shutdown()?);
    let app = tokio::select! {
        app = AppBuilder::from_env()?.build() => app?,
        () = &mut shutdown => {
            tracing::info!("stopping before the start");
            return Ok(());
        }
    };
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await?;
    tracing::info!(address = %listener.local_addr()?, "TextQ listening");
    let listener = Impatient {
        listener,
        limit: STALL_LIMIT,
    };

    // The server ends by itself as soon as it may and has no connections. Let it do so only
    // after the signal has arrived here, because more has to happen before the exit.
    let stopping = Arc::new(Notify::new());
    let stop = {
        let stopping = stopping.clone();
        async move { stopping.notified().await }
    };
    let server = axum::serve(listener, app.router()).with_graceful_shutdown(stop);
    let mut server = std::pin::pin!(server.into_future());
    tokio::select! {
        result = &mut server => return Ok(result?),
        () = shutdown => stopping.notify_one(),
    }
    // One stalled client must not hold the process until the platform kills it.
    tracing::info!("shutting down");
    let deadline = Instant::now() + grace;
    app.begin_shutdown(grace);
    match timeout_at(deadline, server).await {
        Ok(result) => result?,
        Err(_) => tracing::warn!("closing connections that did not finish in time"),
    }
    // Writes outlive their connections.
    if !app.drain(deadline - Instant::now()).await {
        tracing::warn!("stopping with unfinished writes");
    }
    Ok(())
}

/// Listen for the signals that stop the server from now on, and wait for the first one.
fn shutdown() -> std::io::Result<impl Future<Output = ()>> {
    #[cfg(unix)]
    {
        use signal::unix::{SignalKind, signal};

        let mut terminate = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        Ok(async move {
            tokio::select! {
                _ = terminate.recv() => (),
                _ = interrupt.recv() => (),
            }
        })
    }
    #[cfg(not(unix))]
    Ok(async {
        let _ = signal::ctrl_c().await;
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_or_invalid_log_filter_keeps_the_default() {
        for rules in [None, Some(""), Some(" "), Some("a=b=c")] {
            let filter = log_filter(rules.map(str::to_owned));
            assert_eq!(filter.to_string(), "lancedb_textq=info", "{rules:?}");
        }
        assert_eq!(log_filter(Some("debug".into())).to_string(), "debug");
    }
}
