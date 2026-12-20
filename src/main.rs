use std::{env, net::Ipv4Addr};

use anyhow::Context;
use lancedb_textq::{CacheConfig, EncryptionConfig, SearchProfiles, app_with_profiles};
use serde::de::DeserializeOwned;
use tokio::{net::TcpListener, signal};
use tracing_subscriber::EnvFilter;

fn scoped_keys<T: DeserializeOwned>(name: &str) -> anyhow::Result<Vec<T>> {
    let raw = match env::var(name) {
        Ok(raw) => raw,
        Err(env::VarError::NotPresent) => return Ok(Vec::new()),
        Err(env::VarError::NotUnicode(_)) => anyhow::bail!("{name} must be UTF-8"),
    };
    // Serde type errors can include the value that failed to parse.
    serde_json::from_str(&raw).map_err(|e| {
        anyhow::anyhow!(
            "invalid {name} JSON at line {}, column {}",
            e.line(),
            e.column()
        )
    })
}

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
    let port: u16 = env::var("PORT")
        .unwrap_or_else(|_| "8080".into())
        .parse()
        .context("invalid PORT")?;
    let api = app_with_profiles(
        &uri,
        &master,
        scoped_keys("TEXTQ_SEARCH_KEYS")?,
        scoped_keys("TEXTQ_WRITE_KEYS")?,
        CacheConfig::from_env()?,
        EncryptionConfig::from_env()?,
        SearchProfiles::from_env()?,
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
