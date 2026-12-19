use std::{env, net::Ipv4Addr};

use anyhow::Context;
use lancedb_textq::{CacheConfig, EncryptionConfig, app_with_encryption};
use tokio::{net::TcpListener, signal};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| "lancedb_textq=info".into()),
        )
        .init();
    let uri = env::var("TEXTQ_URI").unwrap_or_else(|_| "./data".into());
    let master =
        env::var("TEXTQ_MASTER_KEY").context("set TEXTQ_MASTER_KEY to a strong random value")?;
    let keys = serde_json::from_str(&env::var("TEXTQ_SEARCH_KEYS").unwrap_or_else(|_| "[]".into()))
        .context("invalid TEXTQ_SEARCH_KEYS JSON")?;
    let port: u16 = env::var("PORT")
        .unwrap_or_else(|_| "8080".into())
        .parse()
        .context("invalid PORT")?;
    let api = app_with_encryption(
        &uri,
        &master,
        keys,
        CacheConfig::from_env()?,
        EncryptionConfig::from_env()?,
    )
    .await?;
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await?;
    tracing::info!(address = %listener.local_addr()?, "TextQ listening");
    axum::serve(listener, api)
        .with_graceful_shutdown(shutdown())
        .await?;
    Ok(())
}

async fn shutdown() {
    #[cfg(unix)]
    {
        let mut terminate = signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("register SIGTERM handler");
        tokio::select! {
            _ = signal::ctrl_c() => (),
            _ = terminate.recv() => (),
        }
    }
    #[cfg(not(unix))]
    let _ = signal::ctrl_c().await;
}
