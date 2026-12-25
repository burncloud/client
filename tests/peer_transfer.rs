//! Real daemon and QUIC transfers. No internet access or model weights required.
//! All filesystem state, peers, registry credentials, and model data are fixtures.
use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    body::Bytes,
    extract::Path as RoutePath,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use reqwest::Client;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tempfile::tempdir;
use tokio::{
    io::{AsyncBufReadExt, AsyncSeekExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    time::{sleep, timeout},
};

const EXE: &str = env!("CARGO_BIN_EXE_burncloud");
const MIB: usize = 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(60);
const SECRET: &str = "private chat canary: must not leave the seed";
const AUTH: &str = "test-registry-only";

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

async fn damage(path: &Path, offset: usize) -> Result<()> {
    let mut blob = tokio::fs::OpenOptions::new().write(true).open(path).await?;
    blob.seek(std::io::SeekFrom::Start(offset as u64)).await?;
    blob.write_all(&[0xff]).await?;
    blob.flush().await?;
    blob.sync_all().await?;
    Ok(())
}

// A valid GGUF header and a single F32 tensor. The fixture spans
// 4 MiB pieces with a short tail. Swapping or duplicating pieces changes the hash.
fn weights(mib: u8) -> Bytes {
    fixture(mib, MIB)
}

fn fixture(mib: u8, block: usize) -> Bytes {
    fn text(dst: &mut Vec<u8>, s: &str) {
        dst.extend((s.len() as u64).to_le_bytes());
        dst.extend(s.as_bytes());
    }
    let mut v = Vec::with_capacity(mib as usize * block + 256);
    v.extend(b"GGUF");
    v.extend(3u32.to_le_bytes());
    v.extend(1u64.to_le_bytes());
    v.extend(1u64.to_le_bytes());
    text(&mut v, "general.architecture");
    v.extend(8u32.to_le_bytes());
    text(&mut v, "llama");
    text(&mut v, "test.weight");
    v.extend(1u32.to_le_bytes());
    v.extend((u64::from(mib) * block as u64 / 4).to_le_bytes());
    v.extend(0u32.to_le_bytes());
    v.extend(0u64.to_le_bytes());
    v.resize(v.len().next_multiple_of(32), 0);
    for i in 1..=mib {
        v.resize(v.len() + block, i);
    }
    v.into()
}

struct Daemon {
    process: Child,
    url: String,
    client: Client,
    root: PathBuf,
}

impl Daemon {
    fn command() -> Command {
        let mut cmd = Command::new(EXE);
        // A developer's personal registry, relay settings and proxies must not
        // influence the tests. Never point the CLI at a pre-existing daemon.
        for key in std::env::vars_os().map(|(name, _)| name) {
            let s = key.to_string_lossy().to_ascii_lowercase();
            if s.starts_with("burncloud_")
                || s.starts_with("olama_")
                || s.starts_with("ollama_")
                || s.ends_with("_proxy")
            {
                cmd.env_remove(key);
            }
        }
        cmd.env("TOKIO_WORKER_THREADS", "2").kill_on_drop(true);
        cmd
    }

    async fn start(root: &Path, registry: Option<&str>, limit: Option<usize>) -> Result<Self> {
        Self::with_caps(root, registry, limit, None).await
    }

    async fn with_caps(
        root: &Path,
        registry: Option<&str>,
        download: Option<usize>,
        upload: Option<usize>,
    ) -> Result<Self> {
        let mut cmd = Self::command();
        cmd.arg("serve")
            .env("BURNCLOUD_HOST", "127.0.0.1:0")
            .env("BURNCLOUD_MODELS", root)
            .env("BURNCLOUD_P2P_PARALLELISM", "2")
            .env(
                "BURNCLOUD_REGISTRY",
                registry.unwrap_or("http://127.0.0.1:0"),
            )
            .env("BURNCLOUD_REGISTRY_TOKEN", AUTH);
        if root.join("sources.txt").is_file() {
            cmd.env("BURNCLOUD_P2P_SOURCES", root.join("sources.txt"));
        }
        if let Some(rate) = upload {
            cmd.env("BURNCLOUD_P2P_UPLOAD_BPS", rate.to_string());
        }
        if let Some(rate) = download {
            cmd.env("BURNCLOUD_P2P_DOWNLOAD_BPS", rate.to_string());
        }
        let mut process = cmd.stdin(Stdio::null()).stderr(Stdio::piped()).spawn()?;
        let mut stderr =
            BufReader::new(process.stderr.take().context("missing daemon log")?).lines();
        let url = timeout(Duration::from_secs(20), async {
            while let Some(line) = stderr.next_line().await? {
                if let Some((_, address)) = line.split_once(" · ") {
                    return Ok::<_, anyhow::Error>(address.trim_end_matches("/ui").to_string());
                }
            }
            anyhow::bail!("daemon exited before announcing its port")
        })
        .await??;
        tokio::spawn(async move { while let Ok(Some(_)) = stderr.next_line().await {} });
        Ok(Self {
            process,
            url,
            client: Client::builder().no_proxy().timeout(TIMEOUT).build()?,
            root: root.into(),
        })
    }

    async fn kill(mut self) -> Result<()> {
        self.process.kill().await?;
        Ok(())
    }

    async fn cli(&self, args: &[&str], input: &str) -> Result<String> {
        let mut cmd = Self::command()
            .args(args)
            .env("BURNCLOUD_HOST", &self.url)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        cmd.stdin
            .take()
            .context("missing CLI stdin")?
            .write_all(input.as_bytes())
            .await?;
        let output = timeout(TIMEOUT, cmd.wait_with_output()).await??;
        ensure!(
            output.status.success(),
            "CLI {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim().into())
    }

    async fn post(&self, path: &str, body: Value) -> Result<Value> {
        let response = self
            .client
            .post(format!("{}/api/{path}", self.url))
            .json(&body)
            .send()
            .await?;
        let status = response.status();
        let record: Value = response.json().await?;
        ensure!(
            status.is_success() && record["error"].is_null(),
            "{path} returned {status} {}",
            record["error"]
        );
        Ok(record)
    }

    async fn status(&self) -> Result<Value> {
        Ok(self
            .client
            .get(format!("{}/api/p2p", self.url))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    fn blob(&self, hash: &str) -> PathBuf {
        self.root.join("blobs").join(hash.replace(':', "-"))
    }

    async fn install(&self, bytes: &Bytes, hash: &str) -> Result<()> {
        self.client
            .post(format!("{}/api/blobs/{hash}", self.url))
            .body(bytes.clone())
            .send()
            .await?
            .error_for_status()?;
        self.post(
            "create",
            json!({
                "model":"demo","files":{"demo.gguf":hash},"system":SECRET,
                "messages":[{"role":"user","content":SECRET}],
                "parameters":{"num_ctx":1536}, "stream":false
            }),
        )
        .await?;
        Ok(())
    }

    async fn share(&self) -> Result<String> {
        let response = self.post("p2p/share", json!({"model":"demo"})).await?;
        Ok(response["ticket"]
            .as_str()
            .context("missing peer ticket")?
            .to_owned())
    }

    async fn reject(&self, ticket: &str) -> Result<()> {
        let r = self
            .client
            .post(format!("{}/api/p2p/fetch", self.url))
            .json(&json!({"model":"rejected","tickets":[ticket],"stream":false}))
            .send()
            .await?;
        ensure!(
            !r.status().is_success(),
            "an invalid source must not produce a successful response"
        );
        ensure!(
            r.json::<Value>().await?["error"].is_string(),
            "missing rejection reason"
        );
        let missing = self
            .client
            .post(format!("{}/api/show", self.url))
            .json(&json!({"model":"rejected"}))
            .send()
            .await?;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        Ok(())
    }

    async fn verify(&self, name: &str, hash: &str) -> Result<Value> {
        let data = tokio::fs::read(self.blob(hash)).await?;
        assert_eq!(digest(&data), hash);
        let info = self.post("show", json!({"model":name})).await?;
        assert!(!info.to_string().contains(SECRET));
        Ok(info)
    }
}

#[tokio::test]
async fn two_senders_cli_and_revocation_survive_restart() -> Result<()> {
    let tmp = tempdir()?;
    let seed_dir = tmp.path().join("seed-a");
    let dest = tmp.path().join("client");
    let first = Daemon::start(&seed_dir, None, None).await?;
    let second = Daemon::start(&tmp.path().join("seed-b"), None, None).await?;
    let client = Daemon::start(&dest, None, None).await?;
    let data = weights(17);
    let hash = digest(&data);
    first.install(&data, &hash).await?;
    second.install(&data, &hash).await?;
    let a = first.cli(&["p2p", "share", "demo"], "").await?;
    let b = second.share().await?;
    assert!(a.starts_with("burncloud1_") && b.starts_with("burncloud1_"));
    // Ticket data is unchanged. Check import of an existing 0.3.0
    // capability and mixed-version downloads after a restart.
    let b = b.replacen("burncloud1_", "olama1_", 1);
    ensure!(
        !a.is_empty() && a.lines().count() == 1 && a != b,
        "expected two distinct tickets"
    );
    let status = first.status().await?;
    let id = status["node_id"].as_str().context("missing seed ID")?;
    assert!(!status.to_string().contains(&a));
    first.kill().await?;
    let first = Daemon::start(&seed_dir, None, None).await?;
    let restart = first.status().await?;
    assert_eq!(restart["node_id"], id);
    assert_eq!(restart["shares"].as_array().unwrap().len(), 1);

    client.post("p2p/add", json!({"tickets":[a]})).await?;
    client.kill().await?;
    let client = Daemon::start(&dest, None, None).await?;
    let saved = client.status().await?;
    assert_eq!(saved["peers"].as_array().unwrap().len(), 1);
    assert_eq!(saved["peers"][0]["digest"], hash);
    assert!(!saved.to_string().contains(&a));
    client
        .post("p2p/remove", json!({"id":saved["peers"][0]["id"]}))
        .await?;
    assert_eq!(client.status().await?["peers"], json!([]));

    client
        .cli(&["p2p", "fetch", "received", "-"], &format!("{a}\n{b}\n"))
        .await?;
    let info = client.verify("received", &hash).await?;
    assert!(
        !info["parameters"]
            .as_str()
            .unwrap_or_default()
            .contains("1536")
    );
    let stats = client.status().await?;
    assert_eq!(stats["relay"], false);
    assert_eq!(stats["downloaded"], data.len());
    assert_eq!(stats["last"]["completed"], data.len());
    assert_eq!(stats["last"]["peer_bytes"], data.len());
    assert_eq!(stats["last"]["origin_bytes"], 0);
    assert_eq!(stats["last"]["peers"], 2);
    let sources = stats["last"]["sources"].as_array().unwrap();
    let mut total = 0;
    for source in sources {
        let bytes = source["bytes"].as_u64().unwrap();
        let samples = &source["sampled_route_bytes"];
        let sampled_total = ["direct", "relay", "unknown"]
            .iter()
            .map(|key| samples[*key].as_u64().unwrap())
            .sum::<u64>();
        assert_eq!(sampled_total, bytes);
        assert_eq!(samples["relay"], 0, "direct-only run observed relay");
        assert!(matches!(
            source["route"].as_str(),
            Some("direct" | "unknown")
        ));
        assert!(matches!(
            source["last_route"].as_str(),
            Some("direct" | "unknown")
        ));
        total += bytes;
    }
    assert_eq!(total, data.len() as u64);
    assert_eq!(stats["shares"], json!([]));
    let mut sent = 0;
    for server in [&first, &second] {
        let status = server.status().await?;
        let n = status["uploaded"]
            .as_u64()
            .context("missing uploaded bytes")?;
        assert!(n > 0);
        assert_eq!(status["shares"][0]["uploaded"], n);
        sent += n;
    }
    assert_eq!(sent, data.len() as u64);
    first.post("p2p/unshare", json!({"model":"demo"})).await?;
    first.kill().await?;
    let first = Daemon::start(&seed_dir, None, None).await?;
    assert_eq!(first.status().await?["shares"], json!([]));
    // Re-sharing the exact same bytes must not revive a revoked capability.
    let renewed = first.share().await?;
    assert!(renewed != a);
    let fresh = Daemon::start(&tmp.path().join("fresh"), None, None).await?;
    fresh.reject("not-a-ticket").await?;
    fresh.reject(&a).await?;
    assert!(!fresh.blob(&hash).exists());
    fresh
        .post(
            "p2p/fetch",
            json!({"model":"renewed", "tickets":[renewed], "stream":false}),
        )
        .await?;
    fresh.verify("renewed", &hash).await?;
    Ok(())
}

#[tokio::test]
async fn abrupt_exit_resumes_only_verified_pieces() -> Result<()> {
    let tmp = tempdir()?;
    let target = tmp.path().join("target");
    let seed = Daemon::start(&tmp.path().join("seed"), None, None).await?;
    let data = weights(17);
    let hash = digest(&data);
    seed.install(&data, &hash).await?;
    let ticket = seed.share().await?;
    let receiver = Daemon::start(&target, None, Some(2 * MIB)).await?;
    let fetch = json!({"model":"resumed","tickets":[ticket],"stream":false});
    let request = receiver
        .client
        .post(format!("{}/api/p2p/fetch", receiver.url))
        .json(&fetch);
    let download = tokio::spawn(async move { request.send().await });
    timeout(TIMEOUT, async {
        loop {
            ensure!(
                !download.is_finished(),
                "download ended before interruption"
            );
            let s = receiver.status().await?;
            let bytes = s["active"][0]["completed"].as_u64().unwrap_or(0);
            if bytes >= 8 * MIB as u64 && bytes < data.len() as u64 {
                break;
            }
            sleep(Duration::from_millis(30)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert!(!receiver.blob(&hash).exists());
    let part = receiver.blob(&hash).with_extension("swarm.part");
    let map = receiver.blob(&hash).with_extension("swarm.map");
    receiver.kill().await?;
    let _ = download.await?;
    // Leave the completion marker intact for a damaged piece. Only the other
    // pieces should be credited, regardless of their order of arrival.
    let bitmap = tokio::fs::read(&map).await?;
    let mut marked = bitmap
        .iter()
        .zip(data.chunks(4 * MIB).enumerate())
        .filter_map(|(&b, piece)| (b == 1).then_some(piece));
    let (i, _) = marked.next().context("missing completed piece")?;
    damage(&part, i * 4 * MIB + 128).await?;
    let verified: usize = marked.map(|(_, piece)| piece.len()).sum();
    assert!(verified > 0);
    // Preserve a second copy of the interrupted state to test recovery
    // when no working seed is left but the registry can still serve ranges.
    let backup = tmp.path().join("registry-resume");
    let blobs = backup.join("blobs");
    tokio::fs::create_dir_all(&blobs).await?;
    let table = target
        .join("blobs")
        .join(hash.replace(':', "-"))
        .with_extension("swarm.hashes");
    for path in [&part, &map, &table] {
        tokio::fs::copy(path, blobs.join(path.file_name().unwrap())).await?;
    }
    let receiver = Daemon::start(&target, None, None).await?;
    assert_eq!(
        receiver.post("p2p/fetch", fetch).await?["status"],
        "success"
    );
    receiver.verify("resumed", &hash).await?;
    let status = receiver.status().await?;
    assert_eq!(status["active"], json!([]));
    let last = &status["last"];
    let reused = last["reused_bytes"].as_u64().context("no resume counter")?;
    assert_eq!(reused, verified as u64);
    assert!(!part.exists() && !map.exists());
    assert_eq!(
        last["peer_bytes"].as_u64().unwrap() + reused,
        data.len() as u64
    );
    assert_eq!(last["origin_bytes"], 0);
    assert!(!table.exists());

    seed.post("p2p/unshare", json!({"model":"demo"})).await?;
    let ranges = Arc::new(Ranges::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let app = registry(data.clone(), ranges.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let recovered = Daemon::start(&backup, Some(&url), None).await?;
    let body = json!({"model":"demo","tickets":[ticket],"stream":false});
    assert_eq!(recovered.post("pull", body).await?["status"], "success");
    recovered.verify("demo", &hash).await?;
    let status = recovered.status().await?;
    assert_eq!(status["last"]["peer_bytes"], 0);
    assert_eq!(status["last"]["reused_bytes"], verified);
    assert_eq!(status["last"]["origin_bytes"], data.len() - verified);
    assert!(ranges.hits.load(Ordering::Relaxed) > 0);
    server.abort();
    Ok(())
}

// A small authenticated Registry V2 origin. Its metadata must remain
// authoritative even when some of the weights arrive over QUIC.
const ORIGIN_SYSTEM: &str = "published registry instruction";

fn authorized(headers: &HeaderMap) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s == format!("Bearer {AUTH}"))
}

#[derive(Default)]
struct Ranges {
    hits: AtomicU64,
    corrupt: AtomicBool,
}

fn range_response(data: Bytes, headers: &HeaderMap, ranges: &Ranges) -> Response {
    let Some(header) = headers.get(header::RANGE) else {
        return data.into_response();
    };
    let Some((lo, hi)) = header
        .to_str()
        .ok()
        .and_then(|h| h.strip_prefix("bytes="))
        .and_then(|h| h.split_once('-'))
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let start = lo.parse::<usize>().unwrap_or(usize::MAX);
    let end = if hi.is_empty() {
        data.len() - 1
    } else {
        hi.parse::<usize>().unwrap_or(usize::MAX)
    };
    if start > end || end >= data.len() {
        return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
    }
    ranges.hits.fetch_add(1, Ordering::Relaxed);
    let range = format!("bytes {start}-{end}/{}", data.len());
    let body = if ranges.corrupt.load(Ordering::Relaxed) {
        Bytes::from(vec![0xff; end - start + 1])
    } else {
        data.slice(start..=end)
    };
    (
        StatusCode::PARTIAL_CONTENT,
        [(header::CONTENT_RANGE, range)],
        body,
    )
        .into_response()
}

fn registry(data: Bytes, ranges: Arc<Ranges>) -> Router {
    let config = Bytes::from_static(br#"{"model_format":"gguf","model_family":"llama"}"#);
    let cfg = digest(&config);
    let system = digest(ORIGIN_SYSTEM.as_bytes());
    let weights = digest(&data);
    let image = json!({
        "schemaVersion":2,
        "mediaType":"application/vnd.docker.distribution.manifest.v2+json",
        "config":{"mediaType":"application/vnd.docker.container.image.v1+json","size":config.len(),"digest":cfg},
        "layers":[
            {"mediaType":"application/vnd.ollama.image.model","size":data.len(),"digest":weights},
            {"mediaType":"application/vnd.ollama.image.system","size":ORIGIN_SYSTEM.len(),"digest":system}
        ]
    });
    Router::new()
        .route(
            "/v2/library/demo/manifests/latest",
            get(move |headers: HeaderMap| async move {
                if !authorized(&headers) {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                Json(image).into_response()
            }),
        )
        .route(
            "/v2/library/demo/blobs/{key}",
            get(
                move |RoutePath(key): RoutePath<String>, headers: HeaderMap| {
                    let response = if !authorized(&headers) {
                        StatusCode::UNAUTHORIZED.into_response()
                    } else if key == weights {
                        range_response(data.clone(), &headers, &ranges)
                    } else if key == cfg {
                        config.clone().into_response()
                    } else if key == system {
                        ORIGIN_SYSTEM.into_response()
                    } else {
                        StatusCode::NOT_FOUND.into_response()
                    };
                    async move { response }
                },
            ),
        )
}

#[tokio::test]
async fn hybrid_uses_both_sources_and_rejects_corrupt_pieces() -> Result<()> {
    let tmp = tempdir()?;
    let data = weights(17);
    let hash = digest(&data);
    let seed = Daemon::start(&tmp.path().join("seed"), None, None).await?;
    seed.install(&data, &hash).await?;
    let ticket = seed.share().await?;
    let ranges = Arc::new(Ranges::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let app = registry(data.clone(), ranges.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });

    let client = Daemon::start(&tmp.path().join("hybrid"), Some(&url), None).await?;
    client.post("p2p/add", json!({"tickets":[ticket]})).await?;
    let pull = json!({"model":"demo","stream":false});
    assert_eq!(client.post("pull", pull).await?["status"], "success");
    assert_eq!(client.verify("demo", &hash).await?["system"], ORIGIN_SYSTEM);
    let state = client.status().await?;
    let from_peer = state["last"]["peer_bytes"]
        .as_u64()
        .context("missing peer bytes")?;
    let from_origin = state["last"]["origin_bytes"]
        .as_u64()
        .context("missing origin bytes")?;
    assert!(from_peer > 0 && from_origin > 0);
    assert_eq!(from_peer + from_origin, data.len() as u64);
    assert!(ranges.hits.load(Ordering::Relaxed) > 0);

    // A read-only fleet file can be updated without restarting a receiver.
    let dir = tmp.path().join("catalog");
    tokio::fs::create_dir_all(&dir).await?;
    let sources = dir.join("sources.txt");
    tokio::fs::write(&sources, "# Empty fleet").await?;
    let fleet = Daemon::start(&dir, Some(&url), None).await?;
    tokio::fs::write(&sources, format!("# seeds\n{ticket}\n")).await?;
    assert_eq!(
        fleet
            .post("pull", json!({"model":"demo","stream":false}))
            .await?["status"],
        "success"
    );
    let status = fleet.status().await?;
    assert_eq!(status["last"]["peers"], 1);
    assert_eq!(status["peers"], json!([]));
    assert!(!status.to_string().contains(&ticket));
    fleet.verify("demo", &hash).await?;

    // The HTTP origin returns the right status, range and length but wrong
    // bytes. The receiver must retry on the peer instead of committing them.
    let repair = Daemon::start(&tmp.path().join("repair"), Some(&url), None).await?;
    let request = json!({"model":"demo","stream":false,"tickets":[ticket]});
    ranges.corrupt.store(true, Ordering::Relaxed);
    assert_eq!(
        repair.post("pull", request.clone()).await?["status"],
        "success"
    );
    ranges.corrupt.store(false, Ordering::Relaxed);
    let stats = repair.status().await?;
    assert!(stats["last"]["retries"].as_u64().unwrap() > 0);
    assert_eq!(stats["last"]["origin_bytes"], 0);
    assert_eq!(stats["last"]["peer_bytes"], data.len());
    repair.verify("demo", &hash).await?;

    // Modify a byte *after* creating the ticket. The old piece manifest can
    // no longer authenticate what is on the seed's disk.
    damage(&seed.blob(&hash), MIB).await?;
    let fresh = Daemon::start(&tmp.path().join("broken"), Some(&url), None).await?;
    fresh.reject(&ticket).await?;
    assert!(!fresh.blob(&hash).exists());
    assert_eq!(fresh.post("pull", request).await?["status"], "success");
    assert_eq!(fresh.verify("demo", &hash).await?["system"], ORIGIN_SYSTEM);
    seed.post("p2p/unshare", json!({"model":"demo"})).await?;
    let final_client = Daemon::start(&tmp.path().join("fallback"), Some(&url), None).await?;
    let pull = json!({"model":"demo","tickets":[ticket],"stream":false});
    assert_eq!(final_client.post("pull", pull).await?["status"], "success");
    final_client.verify("demo", &hash).await?;
    assert_eq!(final_client.status().await?["downloaded"], 0);
    server.abort();
    Ok(())
}

/// A controlled local comparison, not a WAN performance target. Time covers the
/// HTTP request, peer negotiation, transfer, final verification and publication.
/// Every run has a clean receiver and the same two-way concurrency limit.
#[tokio::test]
#[ignore = "local benchmark, run with --ignored --nocapture in release mode"]
async fn compare_one_and_two_senders() -> Result<()> {
    let tmp = tempdir()?;
    let data = weights(32);
    let hash = digest(&data);
    let mut seeds = Vec::new();
    let mut links = Vec::new();
    for i in 0..2 {
        let seed = Daemon::with_caps(
            &tmp.path().join(format!("seed-{i}")),
            None,
            None,
            Some(8 * MIB),
        )
        .await?;
        seed.install(&data, &hash).await?;
        links.push(seed.share().await?);
        assert_eq!(seed.status().await?["upload_limit_bps"], 8 * MIB);
        seeds.push(seed);
    }
    println!(
        "Local QUIC test: {} bytes, 8 MiB/s upload cap per sender, concurrency 2",
        data.len()
    );
    let mut measurements = [[0_f64; 3]; 2];
    let mib = data.len() as f64 / MIB as f64;
    for (round, order) in [[1, 2], [2, 1], [1, 2]].into_iter().enumerate() {
        // Alternate the running order to mitigate warm-up effects.
        for count in order {
            let dir = tmp.path().join(format!("client-{round}-{count}"));
            let client = Daemon::start(&dir, None, None).await?;
            let request = json!({"model":"received","tickets":&links[..count],"stream":false});
            let start = Instant::now();
            let res = client.post("p2p/fetch", request).await?;
            let secs = start.elapsed().as_secs_f64();
            measurements[count - 1][round] = secs;
            assert_eq!(res["status"], "success");
            client.verify("received", &hash).await?;
            let snapshot = client.status().await?;
            let stats = &snapshot["last"];
            assert_eq!(stats["peers"], count);
            assert_eq!(stats["peer_bytes"], data.len());
            assert_eq!(stats["origin_bytes"], 0);
            assert_eq!(stats["reused_bytes"], 0);
            println!(
                "round {} | {count} sender(s) | {secs:.3} s | {:.2} MiB/s | {}",
                round + 1,
                mib / secs,
                stats["sources"]
            );
            client.kill().await?;
            tokio::fs::remove_dir_all(dir).await?;
        }
    }
    let [one, two] = measurements.map(|mut samples| {
        samples.sort_by(f64::total_cmp);
        samples[1]
    });
    println!(
        "median | 1: {one:.3} s ({:.2} MiB/s) | 2: {two:.3} s ({:.2} MiB/s) | ratio {:.3}x",
        mib / one,
        mib / two,
        one / two
    );
    Ok(())
}

#[tokio::test]
async fn slow_final_piece_is_raced_without_double_counting() -> Result<()> {
    let tmp = tempdir()?;
    let data = weights(9);
    let hash = digest(&data);
    // Any full piece on this sender would need 256 seconds without a backup.
    let slow = Daemon::with_caps(&tmp.path().join("slow"), None, None, Some(16384)).await?;
    let fast = Daemon::start(&tmp.path().join("fast"), None, None).await?;
    let client = Daemon::start(&tmp.path().join("receiver"), None, None).await?;
    for node in [&slow, &fast] {
        node.install(&data, &hash).await?;
    }
    let links = [slow.share().await?, fast.share().await?];
    let fetch = json!({"model":"received","tickets":links,"stream":false});
    let res = client.post("p2p/fetch", fetch.clone()).await?;
    assert_eq!(res["status"], "success");
    let status = client.status().await?;
    assert_eq!(status["last"]["hedges"], 1);
    assert_eq!(status["last"]["peer_bytes"], data.len());
    assert_eq!(status["last"]["completed"], data.len());
    assert_eq!(status["last"]["peers"], 1);
    client.verify("received", &hash).await?;
    // Fetching again does not erase a name or its settings by default.
    assert!(client.post("p2p/fetch", fetch.clone()).await.is_err());
    let mut replacement = fetch;
    replacement["replace"] = json!(true);
    client.post("p2p/fetch", replacement).await?;
    assert_eq!(client.status().await?["last"]["reused_bytes"], data.len());
    Ok(())
}

#[tokio::test]
async fn mismatched_pins_do_not_publish_even_with_one_healthy_sender() -> Result<()> {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let tmp = tempdir()?;
    let data = weights(5);
    let hash = digest(&data);
    let seed = Daemon::start(&tmp.path().join("seed"), None, None).await?;
    seed.install(&data, &hash).await?;
    let link = seed.share().await?;
    let raw = URL_SAFE_NO_PAD.decode(link.strip_prefix("burncloud1_").context("ticket")?)?;
    let ticket: Value = serde_json::from_slice(&raw)?;
    for key in ["index", "digest"] {
        let mut tampered = ticket.clone();
        tampered["content"][key] = json!(format!("sha256:{}", "f".repeat(64)));
        let forged = format!(
            "burncloud1_{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&tampered)?)
        );
        let client = Daemon::start(&tmp.path().join(key), None, None).await?;
        client.reject(&forged).await?;
        assert!(!client.blob(&hash).exists());
        assert!(
            !client
                .blob(tampered["content"]["digest"].as_str().unwrap())
                .exists()
        );
    }
    Ok(())
}

#[tokio::test]
async fn switching_to_peers_authenticates_only_complete_http_pieces() -> Result<()> {
    let tmp = tempdir()?;
    let data = weights(13);
    let hash = digest(&data);
    let seed = Daemon::start(&tmp.path().join("seed"), None, None).await?;
    seed.install(&data, &hash).await?;
    let ticket = seed.share().await?;
    let client = Daemon::start(&tmp.path().join("dest"), None, None).await?;
    let prefix = client.blob(&hash).with_extension("partial");
    // Two full 4 MiB pieces (one damaged), then half of a third.
    tokio::fs::write(&prefix, &data[..10 * MIB]).await?;
    damage(&prefix, MIB).await?;
    let fetch = json!({"model":"demo","stream":false,"tickets":[ticket]});
    client.post("p2p/fetch", fetch).await?;
    client.verify("demo", &hash).await?;
    assert!(!prefix.exists());
    let status = client.status().await?;
    let stats = &status["last"];
    assert_eq!(stats["reused_bytes"], 4 * MIB);
    assert_eq!(stats["peer_bytes"], data.len() - 4 * MIB);
    assert_eq!(stats["origin_bytes"], 0);
    assert_eq!(stats["completed"], data.len());
    Ok(())
}

#[tokio::test]
async fn trusted_registry_cache_hit_does_not_start_a_peer_listener() -> Result<()> {
    let tmp = tempdir()?;
    let data = weights(5);
    let hash = digest(&data);
    let seed = Daemon::start(&tmp.path().join("seed"), None, None).await?;
    seed.install(&data, &hash).await?;
    let ticket = seed.share().await?;
    seed.kill().await?;
    let ranges = Arc::new(Ranges::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let app = registry(data.clone(), ranges.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let client = Daemon::start(&tmp.path().join("cached"), Some(&url), None).await?;
    let stale = ["partial", "swarm.part", "swarm.map", "swarm.hashes"]
        .map(|ext| client.blob(&hash).with_extension(ext));
    for path in &stale {
        tokio::fs::write(path, b"interrupted").await?;
    }
    client.install(&data, &hash).await?;
    client
        .post(
            "pull",
            json!({"model":"demo","stream":false,"tickets":[ticket]}),
        )
        .await?;
    assert_eq!(client.verify("demo", &hash).await?["system"], ORIGIN_SYSTEM);
    let status = client.status().await?;
    assert_eq!(status["node_id"], "");
    assert!(stale.iter().all(|path| !path.exists()));
    assert_eq!(status["last"]["reused_bytes"], data.len());
    assert_eq!(status["last"]["peer_bytes"], 0);
    assert_eq!(ranges.hits.load(Ordering::Relaxed), 0);
    server.abort();
    Ok(())
}

#[tokio::test]
async fn raw_gguf_import_is_pinned_and_never_replaces_a_model() -> Result<()> {
    let root = tempdir()?;
    let server = Daemon::start(root.path(), Some("off"), None).await?;
    let payload = weights(9); // exceeds the JSON limit, stays streaming
    let expected = digest(&payload);
    let send = |data: Bytes, pin: &str| {
        server
            .client
            .post(format!("{}/api/import", server.url))
            .query(&[("model", "imported"), ("sha256", pin)])
            .body(data)
            .send()
    };
    let bad = Bytes::from_static(b"not a gguf");
    assert!(
        send(bad.clone(), &digest(&bad))
            .await?
            .status()
            .is_client_error()
    );
    assert!(
        send(payload.clone(), &"0".repeat(64))
            .await?
            .status()
            .is_client_error()
    );
    let tags = || server.client.get(format!("{}/api/tags", server.url)).send();
    let before = tags().await?.json::<Value>().await?;
    assert_eq!(before["registry"], false);
    assert_eq!(before["models"], json!([]));
    let uploaded = send(payload, &expected[7..])
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert_eq!(uploaded["digest"], expected);
    // The server rejects a duplicate before reading its body. Keep this
    // valid second GGUF within one write so an intentional early close
    // cannot race the client's socket writer and hide the rejection reason.
    let second = fixture(1, 256);
    let rejected = send(second.clone(), &digest(&second)).await?;
    assert!(rejected.status().is_client_error());
    assert!(
        rejected.json::<Value>().await?["error"]
            .as_str()
            .unwrap()
            .contains("already exists")
    );
    let verified = server.post("verify", json!({"model":"imported"})).await?;
    assert_eq!(verified["verified"], true);
    assert_eq!(verified["digest"], expected);
    let save = server
        .client
        .post(format!("{}/api/create", server.url))
        .json(&json!({"from":"imported","model":"copy","expected_digest":digest(&second)}))
        .send()
        .await?;
    assert_eq!(save.status(), StatusCode::CONFLICT);
    server.kill().await
}
