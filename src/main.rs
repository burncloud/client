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
#[cfg(feature = "inference")]
mod worker;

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
    #[cfg(not(feature = "inference"))]
    ensure!(
        !["PORT", "MODEL", "SHA256", "KEY_FILE", "MAX_TOKENS"]
            .iter()
            .any(|suffix| std::env::var_os(format!("BURNCLOUD_WORKER_{suffix}")).is_some()),
        "this peer-only build cannot serve a shared Worker"
    );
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
    #[cfg(feature = "inference")]
    let engine = engine::Engine::new()?;
    #[cfg(feature = "inference")]
    let worker = worker::Worker::bind(store.clone(), engine.clone()).await?;
    let app = api::router(
        store,
        #[cfg(feature = "inference")]
        engine,
        #[cfg(feature = "inference")]
        worker.as_ref().map(|(_, w)| w.clone()),
    );
    eprintln!(
        "BurnCloud Node {} · http://{}/ui",
        env!("CARGO_PKG_VERSION"),
        listener.local_addr()?
    );
    #[cfg(feature = "inference")]
    if let Some((worker_listener, worker)) = worker {
        eprintln!(
            "BurnCloud Worker · http://{}",
            worker_listener.local_addr()?
        );
        let (shutdown, local_rx) = tokio::sync::watch::channel(false);
        let mut worker_rx = local_rx.clone();
        let mut local_rx = local_rx;
        let signal = tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            let _ = shutdown.send(true);
        });
        tokio::try_join!(
            async move {
                axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        let _ = local_rx.changed().await;
                    })
                    .await
            },
            async move {
                axum::serve(worker_listener, worker.router())
                    .with_graceful_shutdown(async move {
                        let _ = worker_rx.changed().await;
                    })
                    .await
            }
        )?;
        signal.abort();
        return Ok(());
    }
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
