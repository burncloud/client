//! A different service may already own 11434. Never forward work to it.
use anyhow::{Result, ensure};
use axum::{Json, Router, extract::Request};
use serde_json::json;
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{process::Command, time::timeout};

fn isolated(root: &Path, addr: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_burncloud"));
    cmd.current_dir(root)
        .env_clear()
        .env("PATH", root)
        .env("HOME", root)
        .env("BURNCLOUD_MODELS", root.join("unused"))
        .env("BURNCLOUD_REGISTRY", "off")
        .env("BURNCLOUD_HOST", addr)
        .env("OLLAMA_HOST", addr)
        .env("BURNCLOUD_NUM_THREAD", "1")
        .env("TOKIO_WORKER_THREADS", "2")
        .kill_on_drop(true);
    // Windows Winsock providers use the OS directory to load their DLLs.
    // The isolated child still must not inherit credentials, proxy settings
    // or the user's PATH. Retain only the essential system root and set the
    // profile to the same fresh directory as HOME.
    #[cfg(windows)]
    {
        let system_root = std::env::var_os("SystemRoot").expect("Windows requires SystemRoot");
        cmd.env("SystemRoot", &system_root)
            .env("WINDIR", &system_root)
            .env("USERPROFILE", root);
    }
    cmd
}

type Requests = Arc<Mutex<Vec<String>>>;
async fn decoy() -> Result<(String, Requests)> {
    let log = Requests::default();
    let hits = log.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("http://{}", listener.local_addr()?);
    let router = Router::new().fallback(move |req: Request| async move {
        hits.lock()
            .unwrap()
            .push(format!("{} {}", req.method(), req.uri()));
        Json(json!({"version":env!("CARGO_PKG_VERSION"),"runtime":"another-product"}))
    });
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Ok((address, log))
}

#[tokio::test]
async fn wrong_runtime_receives_only_identity_probes() -> Result<()> {
    let (addr, log) = decoy().await?;
    let home = tempfile::tempdir()?;
    for args in [
        &["run", "demo", "sensitive prompt"][..],
        &["deploy", "demo", "--file", "private.gguf"],
        &["rm", "demo"],
    ] {
        let result = timeout(
            Duration::from_secs(15),
            isolated(home.path(), &addr).args(args).output(),
        )
        .await??;
        ensure!(
            !result.status.success()
                && String::from_utf8_lossy(&result.stderr).contains("BurnCloud Node"),
            "wrong failure: {:?}",
            result
        );
    }
    assert_eq!(*log.lock().unwrap(), ["GET /api/runtime"; 3]);
    Ok(())
}

#[cfg(feature = "inference")]
#[tokio::test]
#[ignore = "set BURNCLOUD_TEST_CHAT and BURNCLOUD_TEST_EMBED to trusted GGUF paths"]
async fn real_inference_needs_no_service_path_or_model_store() -> Result<()> {
    let (addr, log) = decoy().await?;
    let home = tempfile::tempdir()?;
    for (variable, extra) in [
        ("BURNCLOUD_TEST_CHAT", &["--num-predict", "12"][..]),
        ("BURNCLOUD_TEST_EMBED", &["--embed"][..]),
    ] {
        let file = std::fs::canonicalize(std::env::var(variable)?)?;
        let mut cmd = isolated(home.path(), &addr);
        let result = timeout(
            Duration::from_secs(90),
            cmd.arg("infer")
                .arg(file)
                .args(["What is the capital of France?", "--json"])
                .args(extra)
                .output(),
        )
        .await??;
        ensure!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let metrics: serde_json::Value = serde_json::from_slice(&result.stdout)?;
        if variable == "BURNCLOUD_TEST_CHAT" {
            ensure!(
                metrics["response"]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty()),
                "empty output: {metrics}"
            );
            eprintln!("direct generation: {metrics}");
        } else {
            let values = metrics["embeddings"][0].as_array().unwrap();
            assert_eq!(values.len(), 384);
            let norm: f64 = values.iter().map(|v| v.as_f64().unwrap().powi(2)).sum();
            ensure!((norm - 1.).abs() < 0.001);
            eprintln!("direct embedding: {} dimensions", values.len());
        }
    }
    let result = isolated(home.path(), &addr)
        .arg("infer")
        .arg(std::env::var("BURNCLOUD_TEST_CHAT")?)
        .args(["hello", "--sha256", &"0".repeat(64)])
        .output()
        .await?;
    ensure!(
        !result.status.success()
            && String::from_utf8_lossy(&result.stderr).contains("SHA-256 mismatch")
    );
    assert!(log.lock().unwrap().is_empty());
    assert!(!home.path().join("unused").exists());
    Ok(())
}
