#![forbid(unsafe_code)]

#[cfg(feature = "inference")]
mod admission;
mod api;
mod cli;
#[cfg(feature = "inference")]
mod compat;
mod config;
#[cfg(feature = "inference")]
mod cpu;
#[cfg(feature = "inference")]
mod direct;
#[cfg(feature = "inference")]
mod engine;
mod hardware;
mod modelfile;
mod options;
mod p2p;
mod pilot;
#[cfg(feature = "inference")]
mod prompt;
#[cfg(feature = "inference")]
mod protocol;
mod store;
mod time_compat;
#[cfg(feature = "inference")]
mod tools;
mod transport;
mod verification;

use anyhow::{Context, Result, ensure};

fn base_url() -> String {
    let mut host =
        crate::config::var("BURNCLOUD_HOST").unwrap_or_else(|_| "127.0.0.1:11434".into());
    if !host.contains("://") {
        host = format!("http://{host}");
    }
    if let Ok(mut url) = reqwest::Url::parse(&host) {
        if url.port().is_none() && !host.ends_with(":80") && !host.ends_with(":443") {
            let _ = url.set_port(Some(11434));
        }
        return url.as_str().trim_end_matches('/').to_owned();
    }
    host
}

async fn serve() -> Result<()> {
    #[cfg(feature = "inference")]
    cpu::require_inference_cpu()?;
    let url = reqwest::Url::parse(&base_url()).context("invalid BURNCLOUD_HOST")?;
    ensure!(
        url.scheme() == "http"
            && url.path() == "/"
            && url.username().is_empty()
            && url.password().is_none(),
        "serve expects a local HTTP address"
    );
    let host = url.host_str().context("BURNCLOUD_HOST requires a host")?;
    let port = url.port_or_known_default().context("invalid port")?;
    let address = match host {
        "localhost" => std::net::Ipv4Addr::LOCALHOST.into(),
        other => other
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .context("use a loopback IP or localhost")?,
    };
    ensure!(
        address.is_loopback(),
        "BurnCloud Node serves local clients only. Use a loopback IP."
    );
    let listener = tokio::net::TcpListener::bind((address, port))
        .await
        .with_context(|| {
            format!("cannot bind {address} port {port}. Set BURNCLOUD_HOST to an unused address")
        })?;
    let root = config::models()?;
    // Each daemon owns its grants in memory. Two processes on the same
    // store could otherwise race revocations or overwrite saved contacts.
    std::fs::create_dir_all(&root)?;
    let owner = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.join(".daemon.lock"))?;
    owner
        .try_lock()
        .context("BURNCLOUD_MODELS is already in use by another daemon")?;
    let store = store::Store::new(root)?;
    store.network.restore().await?;
    let app = api::router(
        store,
        #[cfg(feature = "inference")]
        engine::Engine::new()?,
    );
    eprintln!(
        "BurnCloud Node {} · http://{}/ui",
        env!("CARGO_PKG_VERSION"),
        listener.local_addr()?
    );
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    cli::run().await
}
