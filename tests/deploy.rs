//! CLI deployment against isolated daemons. The test registry and peer share
//! synthetic GGUF bytes. Only opt-in tests need real models.
use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    http::StatusCode,
    routing::{get, post},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    process::{Output, Stdio},
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::{Child, Command},
    time::timeout,
};

fn command() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_burncloud"));
    for key in std::env::vars_os().map(|(k, _)| k) {
        let name = key.to_string_lossy().to_ascii_lowercase();
        if name.starts_with("burncloud_")
            || name.starts_with("olama_")
            || name.starts_with("ollama_")
            || name.ends_with("_proxy")
        {
            cmd.env_remove(key);
        }
    }
    cmd.kill_on_drop(true).env("TOKIO_WORKER_THREADS", "2");
    cmd
}

async fn cli(host: &str, args: &[&str], input: &str) -> Result<Output> {
    let mut child = command()
        .env("BURNCLOUD_HOST", host)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .context("CLI stdin")?
        .write_all(input.as_bytes())
        .await?;
    Ok(timeout(Duration::from_secs(120), child.wait_with_output()).await??)
}

fn success(output: Output) -> Result<String> {
    ensure!(
        output.status.success(),
        "CLI failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

struct Daemon {
    _child: Child,
    root: TempDir,
    host: String,
}

impl Daemon {
    async fn start(registry: &str) -> Result<Self> {
        let root = tempfile::tempdir()?;
        let mut child = command()
            .arg("serve")
            .env("BURNCLOUD_MODELS", root.path())
            .env("BURNCLOUD_HOST", "127.0.0.1:0")
            .env("BURNCLOUD_REGISTRY", registry)
            .env("BURNCLOUD_NUM_THREAD", "1")
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut lines = BufReader::new(child.stderr.take().context("daemon stderr")?).lines();
        let host = timeout(Duration::from_secs(20), async {
            while let Some(line) = lines.next_line().await? {
                if let Some((_, address)) = line.split_once(" · ") {
                    return Ok::<_, anyhow::Error>(address.trim_end_matches("/ui").to_owned());
                }
            }
            anyhow::bail!("daemon failed to start")
        })
        .await??;
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
        Ok(Self {
            _child: child,
            root,
            host,
        })
    }
    async fn run(&self, args: &[&str]) -> Result<String> {
        success(cli(&self.host, args, "").await?)
    }
    async fn json(&self, args: &[&str]) -> Result<Value> {
        Ok(serde_json::from_str(&self.run(args).await?)?)
    }
}

fn digest(data: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(data))
}

fn tiny_gguf() -> Vec<u8> {
    let mut data = b"GGUF".to_vec();
    data.extend(3_u32.to_le_bytes()); // version
    data.extend(1_u64.to_le_bytes()); // one tensor
    data.extend(0_u64.to_le_bytes()); // no key-value entries
    data.extend(1_u64.to_le_bytes()); // one-character name
    data.push(b'x');
    data.extend(1_u32.to_le_bytes()); // one dimension of size one
    data.extend(1_u64.to_le_bytes());
    data.extend(0_u32.to_le_bytes()); // f32
    data.extend(0_u64.to_le_bytes()); // tensor offset
    data.resize(68, 0); // aligned to 32 plus one f32
    data
}

fn mock_daemon() -> Router {
    Router::new().route(
        "/api/runtime",
        get(|| async {
            Json(json!({
                "runtime": "burncloud-node",
                "version": env!("CARGO_PKG_VERSION"),
                "inference": true
            }))
        }),
    )
}

async fn endpoint(router: Router) -> Result<String> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, router).await });
    Ok(address)
}

#[tokio::test]
async fn install_reuse_and_corruption_do_not_replace_existing_files() -> Result<()> {
    let mut weight = tiny_gguf();
    let hash = digest(&weight);
    let config = b"{}";
    let cfg = digest(config);
    let manifest = json!({
        "schemaVersion":2, "mediaType":"application/vnd.docker.distribution.manifest.v2+json",
        "config":{"mediaType":"application/vnd.docker.container.image.v1+json","digest":cfg,"size":config.len()},
        "layers":[{"mediaType":"application/vnd.ollama.image.model","digest":hash,"size":weight.len()}]
    });
    let bytes = weight.clone();
    let registry = endpoint(
        Router::new()
            .route(
                "/v2/library/demo/manifests/latest",
                get(move || async move { Json(manifest) }),
            )
            .route(
                &format!("/v2/library/demo/blobs/{cfg}"),
                get(|| async { b"{}".to_vec() }),
            )
            .route(
                &format!("/v2/library/demo/blobs/{hash}"),
                get(move || async move { bytes }),
            ),
    )
    .await?;
    let node = Daemon::start(&registry).await?;
    let offline = ["deploy", "demo", "--offline", "--verify-only", "--json"];
    let not_found = cli(&node.host, &offline, "").await?;
    assert!(!not_found.status.success() && not_found.stdout.is_empty());
    assert!(String::from_utf8_lossy(&not_found.stderr).contains("--offline"));
    let install = ["deploy", "demo", "--no-p2p", "--verify-only", "--json"];
    let result = node.json(&install).await?;
    assert_eq!(result["source"], "pull");
    assert_eq!(result["status"], "verified");
    assert_eq!(result["digest"], hash);
    assert_eq!(result["size"], weight.len());
    assert_eq!(result["model"], "demo:latest");
    assert_eq!(node.json(&offline).await?["source"], "local");
    #[cfg(not(feature = "inference"))]
    {
        let preload = cli(&node.host, &["deploy", "demo", "--offline", "--json"], "").await?;
        assert!(!preload.status.success() && preload.stdout.is_empty());
        assert!(String::from_utf8_lossy(&preload.stderr).contains("--verify-only"));
    }
    // This must return before trying a registry transfer, even with a broken
    // local blob. Otherwise the registry here would have repaired it silently.
    let file = node.root.path().join("blobs").join(hash.replace(':', "-"));
    weight[65] = 1;
    tokio::fs::write(&file, &weight).await?;
    let bad = cli(&node.host, &install, "").await?;
    assert!(!bad.status.success() && bad.stdout.is_empty());
    assert_eq!(tokio::fs::read(&file).await?, weight);
    tokio::fs::remove_file(&file).await?;
    assert!(!cli(&node.host, &install, "").await?.status.success());
    assert!(!file.exists());
    Ok(())
}

#[tokio::test]
async fn peers_only_does_not_need_registry_or_disclose_tickets() -> Result<()> {
    let node = Daemon::start("http://127.0.0.1:0").await?;
    let target = Daemon::start("http://127.0.0.1:0").await?;
    let dir = node.root.path();
    tokio::fs::write(dir.join("test.gguf"), tiny_gguf()).await?;
    let file = dir.join("Modelfile");
    tokio::fs::write(&file, "FROM ./test.gguf\nSYSTEM Private\n").await?;
    node.run(&["create", "source", "-f", file.to_str().unwrap()])
        .await?;
    let ticket = node.run(&["p2p", "share", "source"]).await?;
    let args = [
        "deploy",
        "local",
        "--peers-only",
        "--peer",
        "-",
        "--verify-only",
        "--json",
    ];
    let output = cli(&target.host, &args, &ticket).await?;
    assert!(!String::from_utf8_lossy(&output.stderr).contains(&ticket));
    let info = success(output)?;
    assert!(!info.contains(&ticket));
    let result: Value = serde_json::from_str(&info)?;
    assert_eq!(result["status"], "verified");
    assert_eq!(result["source"], "p2p/fetch");
    assert_eq!(result["digest"], digest(&tiny_gguf()));
    assert_eq!(target.json(&["ps", "--json"]).await?["models"], json!([]));
    assert!(
        !target
            .run(&["show", "local", "--json"])
            .await?
            .contains("Private")
    );
    Ok(())
}

#[tokio::test]
async fn never_report_ready_for_a_different_resident_digest() -> Result<()> {
    let host = endpoint(
        mock_daemon()
            .route(
                "/api/verify",
                post(|| async {
                    Json(json!({
                        "model": "demo:latest",
                        "verified": true,
                        "size": 68,
                        "digest": digest(&tiny_gguf())
                    }))
                }),
            )
            .route(
                "/api/generate",
                post(|Json(body): Json<Value>| async move {
                    assert_eq!(body["expected_digest"], digest(&tiny_gguf()));
                    assert_eq!(body["keep_alive"], 90);
                    Json(json!({"model":"demo:latest","done":true,"done_reason":"load"}))
                }),
            )
            .route(
                "/api/ps",
                get(|| async {
                    Json(json!({"models": [{
                        "name": "demo:latest",
                        "digest": "f".repeat(64),
                        "expires_at": "9999-12-31T23:59:59Z"
                    }]}))
                }),
            ),
    )
    .await?;
    let result = cli(
        &host,
        &["deploy", "demo", "--keep-alive", "90", "--json"],
        "",
    )
    .await?;
    assert!(!result.status.success() && result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("no longer loaded"));
    Ok(())
}

#[tokio::test]
async fn unrecognized_verify_api_never_triggers_download() -> Result<()> {
    let host = endpoint(mock_daemon().route(
        "/api/verify",
        post(|| async {
            (
                StatusCode::NOT_FOUND,
                Json(json!({"error":"unknown endpoint"})),
            )
        }),
    ))
    .await?;
    let output = cli(&host, &["deploy", "demo", "--json"], "").await?;
    assert!(!output.status.success() && output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unknown endpoint"));
    Ok(())
}

#[tokio::test]
#[cfg(feature = "inference")]
#[ignore = "set BURNCLOUD_TEST_EMBED to a real all-minilm GGUF"]
async fn deploy_and_preload_real_embedding_model() -> Result<()> {
    let node = Daemon::start("http://127.0.0.1:0").await?;
    let gguf = std::path::PathBuf::from(std::env::var("BURNCLOUD_TEST_EMBED")?).canonicalize()?;
    let path = gguf.to_str().context("non-UTF-8 GGUF path")?;
    let state = node
        .json(&[
            "deploy",
            "vector",
            "--file",
            path,
            "--offline",
            "--keep-alive",
            "-1",
            "--json",
        ])
        .await?;
    assert_eq!(state["source"], "file");
    assert_eq!(state["status"], "ready");
    assert_eq!(state["expires_at"], "9999-12-31T23:59:59Z");
    let ps = node.json(&["ps", "--json"]).await?;
    assert_eq!(
        state["digest"],
        format!("sha256:{}", ps["models"][0]["digest"].as_str().unwrap())
    );
    let vector = node
        .json(&["embed", "vector", "--file", path, "deployment"])
        .await?;
    assert_eq!(vector.as_array().unwrap().len(), 384);
    Ok(())
}

#[tokio::test]
async fn local_file_preserves_settings_rejects_collisions_and_never_pulls() -> Result<()> {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    let registry = endpoint(Router::new().fallback(move || async move {
        seen.fetch_add(1, Ordering::SeqCst);
        StatusCode::BAD_GATEWAY
    }))
    .await?;
    let node = Daemon::start(&registry).await?;
    let file = node.root.path().join("model with spaces.gguf");
    let path = file.to_str().unwrap();
    let mut data = tiny_gguf();
    tokio::fs::write(&file, &data).await?;
    let args = [
        "deploy",
        "demo",
        "--file",
        path,
        "--offline",
        "--verify-only",
        "--json",
    ];
    // A stale blob can have a valid header and size but a damaged payload.
    let mut damaged = data.clone();
    damaged[65] = 1;
    let blob = node
        .root
        .path()
        .join("blobs")
        .join(digest(&data).replace(':', "-"));
    tokio::fs::write(&blob, damaged).await?;
    let info = node.json(&args).await?;
    assert_eq!(tokio::fs::read(&blob).await?, data);
    assert_eq!(info["digest"], digest(&data));
    assert_eq!(info["source"], "file");
    assert_eq!(info["status"], "verified");
    let modelfile = node.root.path().join("Modelfile");
    tokio::fs::write(&modelfile, "FROM demo\nSYSTEM Preserved\n").await?;
    node.run(&["create", "private", "-f", modelfile.to_str().unwrap()])
        .await?;
    let before = node.run(&["show", "private", "--json"]).await?;
    assert!(before.contains("Preserved"));
    let same = node
        .json(&[
            "deploy",
            "private",
            "--file",
            path,
            "--verify-only",
            "--json",
        ])
        .await?;
    assert_eq!(same["source"], "local");
    assert_eq!(before, node.run(&["show", "private", "--json"]).await?);
    data[65] = 42;
    tokio::fs::write(&file, &data).await?;
    for action in ["deploy", "run", "embed"] {
        let args = [
            action,
            "private",
            "--file",
            path,
            if action == "deploy" {
                "--verify-only"
            } else {
                "test"
            },
        ];
        let failed = cli(&node.host, &args, "").await?;
        assert!(!failed.status.success() && failed.stdout.is_empty());
        assert!(String::from_utf8_lossy(&failed.stderr).contains("different weights"));
    }
    assert!(
        !node
            .root
            .path()
            .join("blobs")
            .join(digest(&data).replace(':', "-"))
            .exists()
    );
    assert_eq!(before, node.run(&["show", "private", "--json"]).await?);
    tokio::fs::remove_file(&file).await?;
    assert!(
        !cli(
            &node.host,
            &["run", "unknown", "--file", path, "prompt"],
            ""
        )
        .await?
        .status
        .success()
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
#[cfg(feature = "inference")]
#[ignore = "set BURNCLOUD_TEST_CHAT to a real SmolLM2 GGUF"]
async fn run_imports_a_file_without_a_registry_and_generates_text() -> Result<()> {
    let node = Daemon::start("http://127.0.0.1:0").await?;
    let gguf = std::path::PathBuf::from(std::env::var("BURNCLOUD_TEST_CHAT")?).canonicalize()?;
    let path = gguf.to_str().context("non-UTF-8 GGUF path")?;
    let reply = node
        .run(&[
            "run",
            "local",
            "--file",
            path,
            "--num-predict",
            "12",
            "What is the capital of France?",
        ])
        .await?;
    ensure!(!reply.is_empty(), "no answer from locally imported GGUF");
    let state = node
        .json(&["deploy", "local", "--offline", "--verify-only", "--json"])
        .await?;
    assert_eq!(state["source"], "local");
    assert_eq!(state["size"], gguf.metadata()?.len());
    Ok(())
}

#[tokio::test]
async fn deleting_a_verified_local_file_never_triggers_an_implicit_pull() -> Result<()> {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let pulls = Arc::new(AtomicUsize::new(0));
    let seen = pulls.clone();
    let host = endpoint(mock_daemon()
        .route("/api/verify",post(||async {
            Json(json!({"model":"demo:latest","digest":digest(&tiny_gguf()),"size":68,"verified":true}))
        }))
        .route("/api/show",post(||async {
            (StatusCode::NOT_FOUND,Json(json!({"error":"deleted since verification"})))
        }))
        .route("/api/pull",post(move ||async move {
            seen.fetch_add(1,Ordering::SeqCst);
            StatusCode::BAD_GATEWAY
        }))
    ).await?;
    let root = tempfile::tempdir()?;
    let file = root.path().join("demo.gguf");
    tokio::fs::write(&file, tiny_gguf()).await?;
    for action in ["run", "embed"] {
        let result = cli(
            &host,
            &[action, "demo", "--file", file.to_str().unwrap(), "test"],
            "",
        )
        .await?;
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("deleted since verification"));
    }
    assert_eq!(pulls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn direct_https_download_sends_only_the_pinned_request() -> Result<()> {
    let host = endpoint(mock_daemon().route(
        "/api/pull",
        post(|Json(body): Json<Value>| async move {
            assert_eq!(
                body["url"],
                "https://weights.test/demo.gguf?example=private"
            );
            assert_eq!(body["digest"], digest(&tiny_gguf()));
            assert_eq!(body["if_missing"], true);
            assert_eq!(body["stream"], true);
            assert!(body["tickets"].is_null() && body["p2p"].is_null());
            Json(json!({"status":"success"}))
        }),
    ))
    .await?;
    let hash = digest(&tiny_gguf());
    let result = cli(
        &host,
        &[
            "pull",
            "demo",
            "--url",
            "https://weights.test/demo.gguf?example=private",
            "--sha256",
            &hash[7..],
        ],
        "",
    )
    .await?;
    assert!(!String::from_utf8_lossy(&result.stderr).contains("example=private"));
    assert!(success(result)?.is_empty());
    Ok(())
}

#[tokio::test]
async fn url_deployment_checks_pin_on_reuse_and_before_loading() -> Result<()> {
    let hash = digest(&tiny_gguf());
    let node = Daemon::start("off").await?;
    let file = node.root.path().join("local.gguf");
    tokio::fs::write(&file, tiny_gguf()).await?;
    node.run(&[
        "deploy",
        "demo",
        "--file",
        file.to_str().unwrap(),
        "--verify-only",
    ])
    .await?;
    let args = [
        "deploy",
        "demo",
        "--url",
        "https://invalid.test/model.gguf",
        "--verify-only",
        "--json",
        "--sha256",
    ];
    let result = node.json(&[args.as_slice(), &[&hash]].concat()).await?;
    assert_eq!(result["source"], "local");
    let wrong = "0".repeat(64);
    let bad = [args.as_slice(), &[wrong.as_str()]].concat();
    let fail = cli(&node.host, &bad, "").await?;
    assert!(!fail.status.success() && String::from_utf8_lossy(&fail.stderr).contains("--sha256"));

    let host=endpoint(mock_daemon()
        .route("/api/verify",post({
           let count=std::sync::atomic::AtomicUsize::new(0);
           let count=std::sync::Arc::new(count);
           move ||{
             let i=count.fetch_add(1,std::sync::atomic::Ordering::Relaxed);
             async move{
                if i==0 {(StatusCode::NOT_FOUND,Json(json!({"code":"model_not_found"})))}
                else {(StatusCode::OK,Json(json!({"model":"demo:latest","digest":digest(b"changed"),"verified":true,"size":7})))}
             }
           }
        }))
        .route("/api/pull",post(|Json(body):Json<Value>|async move{
            assert_eq!(body["digest"],digest(&tiny_gguf()));
            assert_eq!(body["if_missing"],true);
            Json(json!({"status":"success"}))
        }))
    ).await?;
    let fail = cli(
        &host,
        &[
            "deploy",
            "demo",
            "--url",
            "https://invalid.test/model.gguf",
            "--sha256",
            &hash,
        ],
        "",
    )
    .await?;
    assert!(!fail.status.success() && String::from_utf8_lossy(&fail.stderr).contains("--sha256"));
    Ok(())
}

#[cfg(feature = "inference")]
#[tokio::test]
#[ignore = "set BURNCLOUD_TEST_EMBED to a real all-minilm GGUF"]
async fn peer_deployment_runs_a_real_model_with_both_registries_disabled() -> Result<()> {
    let seed = Daemon::start("off").await?;
    let receiver = Daemon::start("off").await?;
    let path = std::env::var("BURNCLOUD_TEST_EMBED")?;
    let local = seed
        .json(&[
            "deploy",
            "vectors",
            "--file",
            &path,
            "--offline",
            "--verify-only",
            "--json",
        ])
        .await?;
    let ticket = seed.run(&["p2p", "share", "vectors"]).await?;
    let reply = success(
        cli(
            &receiver.host,
            &["deploy", "remote", "--peers-only", "--peer", "-", "--json"],
            &ticket,
        )
        .await?,
    )?;
    let ready: Value = serde_json::from_str(&reply)?;
    assert_eq!(ready["status"], "ready");
    assert_eq!(ready["digest"], local["digest"]);
    assert_eq!(ready["size"], local["size"]);
    assert_eq!(ready["source"], "p2p/fetch");
    drop(seed);
    let vector = receiver
        .json(&["embed", "remote", "independent inference"])
        .await?;
    assert_eq!(vector.as_array().unwrap().len(), 384);
    eprintln!("offline peer deployment: {ready}");
    Ok(())
}

#[tokio::test]
async fn hardware_command_is_local_and_recommendations_are_loopback_only() -> Result<()> {
    let output = cli("127.0.0.1:1", &["hardware", "--json"], "").await?;
    let report: Value = serde_json::from_str(&success(output)?)?;
    assert_eq!(
        report["hardware"]["inference_build"],
        cfg!(feature = "inference")
    );
    assert!(report["hardware"]["gpu_offload_supported"].is_null());
    assert_eq!(report["profiles"].as_array().context("profiles")?.len(), 2);
    assert!(
        report["scope"]
            .as_str()
            .unwrap_or_default()
            .contains("not reservation")
    );
    let daemon = Daemon::start("off").await?;
    let client = reqwest::Client::builder().no_proxy().build()?;
    let response = client
        .get(format!("{}/api/recommendations", daemon.host))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let report: Value = response.json().await?;
    assert_eq!(
        report["hardware"]["inference_build"],
        cfg!(feature = "inference")
    );
    assert!(report["hardware"]["gpu_offload_supported"].is_boolean());
    let denied = client
        .get(format!("{}/api/recommendations", daemon.host))
        .header("Origin", "https://external.invalid")
        .send()
        .await?;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    #[cfg(not(feature = "inference"))]
    {
        assert!(
            report["profiles"]
                .as_array()
                .unwrap()
                .iter()
                .all(|p| p["compute"] == "none")
        );
        let output = cli(
            &daemon.host,
            &["quick-deploy", "chat-small", "--compute", "cpu", "--json"],
            "",
        )
        .await?;
        assert!(!output.status.success());
        let models = daemon.json(&["list", "--json"]).await?;
        assert_eq!(models["models"].as_array().map_or(0, Vec::len), 0);
    }
    Ok(())
}

#[cfg(feature = "inference")]
#[tokio::test]
#[ignore = "set BURNCLOUD_TEST_CHAT and BURNCLOUD_TEST_EMBED to pinned real F16 GGUFs; at least 2 GiB observable RAM headroom"]
async fn quick_deploy_real_pinned_starters_and_refuses_wrong_file() -> Result<()> {
    let daemon = Daemon::start("off").await?;
    let chat = std::env::var("BURNCLOUD_TEST_CHAT")?;
    let embed = std::env::var("BURNCLOUD_TEST_EMBED")?;
    let bad = cli(
        &daemon.host,
        &[
            "quick-deploy",
            "chat-small",
            "--compute",
            "cpu",
            "--file",
            &embed,
            "--json",
        ],
        "",
    )
    .await?;
    ensure!(!bad.status.success(), "wrong pinned fixture accepted");
    ensure!(
        String::from_utf8_lossy(&bad.stderr).contains("pinned starter SHA-256"),
        "unexpected error: {}",
        String::from_utf8_lossy(&bad.stderr)
    );
    let before = daemon.json(&["list", "--json"]).await?;
    assert!(before["models"].as_array().unwrap().is_empty());
    for (profile, file, kind) in [
        ("chat-small", &chat, "text"),
        ("embedding-small", &embed, "embedding"),
    ] {
        let result = daemon
            .json(&[
                "quick-deploy",
                profile,
                "--file",
                file,
                "--compute",
                "cpu",
                "--json",
            ])
            .await?;
        assert_eq!(result["status"], "ready");
        assert_eq!(result["verified"], true);
        assert_eq!(result["compute_requested"], "cpu");
        assert_eq!(result["actual_gpu_placement_verified"], false);
        assert_eq!(result["real_inference"]["kind"], kind);
        assert_eq!(result["real_inference"]["real_result"], true);
        if kind == "embedding" {
            assert_eq!(result["real_inference"]["dimensions"], 384);
        }
    }
    Ok(())
}

#[tokio::test]
async fn quick_deploy_rejects_untrusted_profile_and_pins_network_request() -> Result<()> {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    const SHA: &str = "f535f83ec568d040f88ddc04a199fa6da90923bbb41d4dcaed02caa924d6ef57";
    const MODEL: &str = "burncloud-smollm2:135m";
    for trusted in [false, true] {
        let verifies = Arc::new(AtomicUsize::new(0));
        let pulls = Arc::new(AtomicUsize::new(0));
        let generates = Arc::new(AtomicUsize::new(0));
        let router = mock_daemon()
            .route("/api/recommendations", get(move || async move {
                Json(json!({"profiles":[{
                    "id":"chat-small","model":MODEL,"bytes":270885952,
                    "sha256": if trusted { SHA } else {"wrong"},
                    "cpu_eligible":true,"gpu_eligible":false
                }]}))
            }))
            .route("/api/verify",post({
                let verifies=verifies.clone();
                move || {
                    let verifies=verifies.clone();
                    async move {
                        let n=verifies.fetch_add(1,Ordering::SeqCst);
                        if n==0 {
                            (StatusCode::NOT_FOUND,Json(json!({"code":"model_not_found","error":"missing"})))
                        } else {
                            // A malicious or stale server returns a different
                            // digest even after reporting a successful download.
                            (StatusCode::OK,Json(json!({"verified":true,"model":MODEL,
                                "size":270885952,"digest":format!("sha256:{}","0".repeat(64))})))
                        }
                    }
                }
            }))
            .route("/api/pull",post({
                let pulls=pulls.clone();
                move |Json(body):Json<Value>| {
                    let pulls=pulls.clone();
                    async move {
                        pulls.fetch_add(1,Ordering::SeqCst);
                        assert_eq!(body["model"],MODEL);
                        assert_eq!(body["url"],format!("https://registry.ollama.ai/v2/library/smollm2/blobs/sha256:{SHA}"));
                        assert_eq!(body["digest"],format!("sha256:{SHA}"));
                        assert_eq!(body["if_missing"],true);
                        assert_eq!(body["stream"],true);
                        "{\"status\":\"success\"}\n"
                    }
                }
            }))
            .route("/api/generate",post({
                let generates=generates.clone();
                move || {
                    let generates=generates.clone();
                    async move {
                        generates.fetch_add(1,Ordering::SeqCst);
                        Json(json!({"done":true}))
                    }
                }
            }));
        let address = endpoint(router).await?;
        let result = cli(
            &address,
            &["quick-deploy", "chat-small", "--compute", "cpu", "--json"],
            "",
        )
        .await?;
        assert!(!result.status.success());
        let error = String::from_utf8_lossy(&result.stderr);
        if trusted {
            assert_eq!(verifies.load(Ordering::SeqCst), 2);
            assert_eq!(pulls.load(Ordering::SeqCst), 1);
            assert!(
                error.contains("starter name refers to different weights"),
                "{error}"
            );
        } else {
            assert_eq!(verifies.load(Ordering::SeqCst), 0);
            assert_eq!(pulls.load(Ordering::SeqCst), 0);
            assert!(error.contains("starter profile differs"), "{error}");
        }
        assert_eq!(generates.load(Ordering::SeqCst), 0);
    }
    Ok(())
}
