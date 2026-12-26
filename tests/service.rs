//! End-to-end tests launch the built executable, bind an OS-assigned port, and
//! use an isolated store. No user daemon or model directory is touched.
use anyhow::{Context, Result, ensure};
use reqwest::Client;
use serde_json::{Value, json};
#[cfg(feature = "inference")]
use std::path::PathBuf;
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
};

const EXE: &str = env!("CARGO_BIN_EXE_burncloud");

struct Server {
    _child: Child,
    root: tempfile::TempDir,
    url: String,
    client: Client,
}
impl Server {
    async fn start() -> Result<Self> {
        let root = tempfile::tempdir()?;
        let mut cmd = Command::new(EXE);
        for key in std::env::vars_os().map(|(name, _)| name) {
            let var = key.to_string_lossy().to_ascii_lowercase();
            if var.starts_with("burncloud_") || var.starts_with("olama_") {
                cmd.env_remove(key);
            }
        }
        let mut child = cmd
            .arg("serve")
            .env("BURNCLOUD_HOST", "127.0.0.1:0")
            .env("BURNCLOUD_MODELS", root.path().join("models"))
            .env_remove("BURNCLOUD_REGISTRY")
            .env_remove("BURNCLOUD_REGISTRY_TOKEN")
            .env(
                "BURNCLOUD_P2P",
                if cfg!(windows) { "off" } else { "direct" },
            )
            .env("BURNCLOUD_P2P_PORT", "0")
            .env("BURNCLOUD_P2P_PARALLELISM", "4")
            .env("TOKIO_WORKER_THREADS", "2")
            .env_remove("BURNCLOUD_P2P_SOURCES")
            .env_remove("BURNCLOUD_P2P_UPLOAD_BPS")
            .env_remove("BURNCLOUD_P2P_DOWNLOAD_BPS")
            .env("BURNCLOUD_MAX_LOADED_MODELS", "2")
            .env("BURNCLOUD_MAX_QUEUE", "8")
            .env("BURNCLOUD_NUM_THREAD", "1")
            .env_remove("BURNCLOUD_DEBUG")
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut stderr = BufReader::new(child.stderr.take().context("child stderr")?).lines();
        let url = tokio::time::timeout(Duration::from_secs(20), async {
            while let Some(line) = stderr.next_line().await? {
                if let Some((_, url)) = line.split_once(" · ") {
                    return Ok::<String, anyhow::Error>(url.trim_end_matches("/ui").into());
                }
            }
            anyhow::bail!("server exited before listening")
        })
        .await??;
        tokio::spawn(async move { while let Ok(Some(_)) = stderr.next_line().await {} });
        Ok(Self {
            _child: child,
            root,
            url,
            client: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(120))
                .build()?,
        })
    }
    async fn cli(&self, args: &[&str]) -> Result<String> {
        let result = Command::new(EXE)
            .env("BURNCLOUD_HOST", &self.url)
            .args(args)
            .stdin(Stdio::null())
            .current_dir(self.root.path())
            .kill_on_drop(true)
            .output()
            .await?;
        ensure!(
            result.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        Ok(String::from_utf8(result.stdout)?)
    }
    #[cfg(feature = "inference")]
    async fn post(&self, path: &str, v: Value) -> Result<Value> {
        let r = self
            .client
            .post(format!("{}{path}", self.url))
            .json(&v)
            .send()
            .await?;
        let status = r.status();
        let v: Value = r.json().await?;
        ensure!(status.is_success(), "POST {path} returned {status} {v}");
        Ok(v)
    }
    #[cfg(feature = "inference")]
    async fn models(&self) -> Result<Value> {
        Ok(serde_json::from_str(&self.cli(&["ps", "--json"]).await?)?)
    }
}

#[tokio::test]
async fn http_boundaries_and_cli() -> Result<()> {
    let s = Server::start().await?;
    assert!(
        s.cli(&["version"])
            .await?
            .contains(env!("CARGO_PKG_VERSION"))
    );
    let runtime = s
        .client
        .get(format!("{}/api/runtime", s.url))
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert_eq!(runtime["runtime"], "burncloud-node");
    assert_eq!(runtime["product"], "BurnCloud Node");
    assert_eq!(runtime["version"], env!("CARGO_PKG_VERSION"));
    assert!(runtime["gpu_offload_supported"].is_boolean());
    #[cfg(not(feature = "inference"))]
    assert_eq!(runtime["gpu_offload_supported"], false);
    let ui = s.client.get(format!("{}/ui", s.url)).send().await?;
    assert!(ui.text().await?.contains("<title>BurnCloud Node</title>"));
    let url = format!("{}/api/show", s.url);
    for (data, status) in [
        ("bad", 400),
        (r#"{"name":"../escape"}"#, 400),
        (r#"{"model":"missing"}"#, 404),
    ] {
        let response = s.client.post(&url).body(data).send().await?;
        assert_eq!(response.status().as_u16(), status);
        assert!(response.json::<Value>().await?["error"].is_string());
    }
    for (header, value) in [
        ("Host", "foreign.invalid"),
        ("Origin", "http://foreign.invalid"),
    ] {
        let res = s
            .client
            .post(&url)
            .header(header, value)
            .body("{}")
            .send()
            .await?;
        assert_eq!(res.status(), 403);
    }
    let target = format!("{}/api/blobs/sha256:{}", s.url, "0".repeat(64));
    assert_eq!(
        s.client
            .post(&target)
            .body("mismatch")
            .send()
            .await?
            .status(),
        400
    );
    assert_eq!(s.client.head(&target).send().await?.status(), 404);
    assert_eq!(
        s.client
            .post(format!("{}/api/push", s.url))
            .json(&json!({"model":"x","stream":false}))
            .send()
            .await?
            .status(),
        400
    );
    Ok(())
}

#[tokio::test]
#[cfg(feature = "inference")]
#[ignore = "set BURNCLOUD_TEST_CHAT and BURNCLOUD_TEST_EMBED to SmolLM2 135M and all-minilm GGUF paths"]
async fn real_models() -> Result<()> {
    let s = Server::start().await?;
    for (key, name) in [
        ("BURNCLOUD_TEST_CHAT", "demo"),
        ("BURNCLOUD_TEST_EMBED", "vector"),
    ] {
        let path = PathBuf::from(std::env::var(key)?).canonicalize()?;
        let file = format!(
            "FROM {}\nPARAMETER num_thread 1\n",
            serde_json::to_string(&path)?
        );
        std::fs::write(s.root.path().join("Modelfile"), file)?;
        s.cli(&["create", name]).await?;
    }
    let runtime = s
        .client
        .get(format!("{}/api/runtime", s.url))
        .send()
        .await?
        .json::<Value>()
        .await?;
    if runtime["gpu_offload_supported"] == false {
        for (path, body) in [
            (
                "/api/generate",
                json!({"model":"demo","prompt":"Hello","stream":false,"options":{"num_gpu":1}}),
            ),
            (
                "/api/generate",
                json!({"model":"demo","prompt":"Hello","stream":true,"options":{"num_gpu":1}}),
            ),
            (
                "/api/generate",
                json!({"model":"demo","stream":false,"options":{"num_gpu":1}}),
            ),
            (
                "/api/embed",
                json!({"model":"vector","input":"hello","options":{"num_gpu":1}}),
            ),
        ] {
            let rejected = s
                .client
                .post(format!("{}{path}", s.url))
                .json(&body)
                .send()
                .await?;
            assert_eq!(rejected.status(), 400);
            assert!(
                rejected.json::<Value>().await?["error"]
                    .as_str()
                    .unwrap()
                    .contains("GPU offload is unavailable")
            );
        }
        assert_eq!(s.models().await?["models"], json!([]));
        let cpu = s.post("/api/generate",json!({"model":"demo","prompt":"Hello","stream":false,"options":{"num_gpu":0,"num_predict":4}})).await?;
        assert_eq!(cpu["done"], true);
        assert!(cpu["eval_count"].as_u64().unwrap() > 0);
        assert_eq!(s.models().await?["models"][0]["size_vram"], 0);
        let before_rejection = s.models().await?;
        let rejected = s
            .client
            .post(format!("{}/api/generate", s.url))
            .json(&json!({"model":"demo","prompt":"Hello","stream":false,"options":{"num_gpu":1}}))
            .send()
            .await?;
        assert_eq!(rejected.status(), 400);
        assert_eq!(s.models().await?, before_rejection);

        let unloaded = s
            .post(
                "/api/generate",
                json!({"model":"demo","keep_alive":0,"stream":false,"options":{"num_gpu":1}}),
            )
            .await?;
        assert_eq!(unloaded["done_reason"], "unload");
        assert_eq!(s.models().await?["models"], json!([]));
    }
    // The manifest must still identify the exact weight verified by deploy.
    let verified = s.post("/api/verify", json!({"model":"demo"})).await?;
    assert_eq!(verified["verified"], true);
    let bad = s.client.post(format!("{}/api/generate",s.url))
        .json(&json!({"model":"demo","stream":false,"expected_digest":format!("sha256:{}", "0".repeat(64))}))
        .send().await?;
    assert_eq!(bad.status(), 409);
    assert_eq!(bad.json::<Value>().await?["code"], "model_changed");
    assert_eq!(s.models().await?["models"], json!([]));
    s.cli(&["cp", "demo", "alias"]).await?;
    s.cli(&["rm", "demo"]).await?;
    let exported = s.cli(&["show", "alias", "--modelfile"]).await?;
    std::fs::write(s.root.path().join("copyfile"), exported)?;
    s.cli(&["create", "restored", "-f", "copyfile"]).await?;
    assert!(s.cli(&["show", "restored"]).await?.contains("completion"));
    let prompt = "What is the capital of France?";
    let result = s
        .cli(&["run", "restored", "--num-predict", "12", prompt])
        .await?;
    ensure!(!result.trim().is_empty(), "no CLI output");
    let messages = json!([{"role":"user","content":prompt}]);
    let opts = json!({"temperature":0,"num_predict":16});
    let b = json!({"model":"restored","messages":messages,"stream":false,"options":opts});
    let response = s.post("/api/chat", b.clone()).await?;
    assert_eq!(response["done"], true);
    assert!(response["eval_count"].as_u64().unwrap() > 0);
    let mut stream = b;
    stream["stream"] = json!(true);
    let resp = s
        .client
        .post(format!("{}/api/chat", s.url))
        .json(&stream)
        .send()
        .await?;
    assert_eq!(resp.headers()["content-type"], "application/x-ndjson");
    let records = resp
        .text()
        .await?
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(records.last().unwrap()["done"], true);
    let output: String = records
        .iter()
        .map(|v| v["message"]["content"].as_str().unwrap())
        .collect();
    assert_eq!(response["message"]["content"], output);
    let schema = json!({"type":"object","properties":{"answer":{"enum":["Paris","Tokyo"]}},"required":["answer"],"additionalProperties":false});
    let result=s.post("/api/generate",json!({"model":"alias","prompt":prompt,"format":schema,"stream":false,"options":{"temperature":0,"num_predict":32}})).await?;
    let obj: Value = serde_json::from_str(result["response"].as_str().context("response")?)?;
    assert!(matches!(obj["answer"].as_str(), Some("Paris" | "Tokyo")));
    let stop_request = json!({"model":"alias","messages":messages,"stream":false,
        "options":{"temperature":0,"num_predict":16,"stop":[output.chars().take(3).collect::<String>()]}});
    let early = s.post("/api/chat", stop_request).await?;
    assert_eq!(early["message"]["content"], "");
    assert_eq!(early["done_reason"], "stop");
    let f = json!({"type":"function","function":{"name":"ping","parameters":{"type":"object","properties":{},"additionalProperties":false}}});
    let call=s.post("/v1/chat/completions",json!({"model":"alias","messages":[{"role":"user","content":"call ping"}],"temperature":0,"max_tokens":50,"tools":[f],"tool_choice":"required"})).await?;
    assert_eq!(
        call["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
        "ping"
    );
    s.post(
        "/api/generate",
        json!({"model":"vector","keep_alive":-1,"stream":false}),
    )
    .await?;
    let status = s.models().await?;
    assert_eq!(status["models"].as_array().unwrap().len(), 2);
    assert!(status.to_string().contains("vector:latest"));
    assert!(status.to_string().contains("alias:latest"));
    s.cli(&["stop", "alias"]).await?;
    assert!(!s.models().await?.to_string().contains("alias:latest"));
    assert!(s.models().await?.to_string().contains("vector:latest"));
    let vectors = s
        .post(
            "/api/embed",
            json!({"model":"vector","input":["cat","dog"],"keep_alive":"100ms"}),
        )
        .await?;
    let emb = vectors["embeddings"].as_array().context("embeddings")?;
    assert_eq!(emb.len(), 2);
    assert_ne!(emb[0], emb[1]);
    for v in emb {
        let numbers = v.as_array().unwrap();
        assert_eq!(numbers.len(), 384);
        let norm: f64 = numbers.iter().map(|n| n.as_f64().unwrap().powi(2)).sum();
        assert!((norm - 1.).abs() < 1e-4);
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!s.models().await?.to_string().contains("vector:latest"));
    let invalid = s
        .client
        .post(format!("{}/api/embed", s.url))
        .json(&json!({"model":"vector","input":"hello ".repeat(600),"truncate":false}))
        .send()
        .await?;
    assert_eq!(invalid.status(), 400);
    // Windows is a local-only pilot until owner-only ACLs are verified.
    // It must refuse sharing real weights and retain the verified local models.
    if cfg!(windows) {
        for model in ["vector", "restored"] {
            let before = s.post("/api/verify", json!({"model":model})).await?;
            let rejected = s
                .client
                .post(format!("{}/api/p2p/share", s.url))
                .json(&json!({"model":model}))
                .send()
                .await?;
            assert_eq!(rejected.status(), 400);
            assert_eq!(
                rejected.json::<Value>().await?["error"],
                "P2P is disabled by BURNCLOUD_P2P"
            );
            assert_eq!(s.post("/api/verify", json!({"model":model})).await?, before);
        }
        let state: Value = serde_json::from_str(&s.cli(&["p2p", "status", "--json"]).await?)?;
        assert_eq!(state["enabled"], false);
        assert_eq!(state["shares"], json!([]));
    } else {
        // First acquire each real weight on a second node. Then fetch from both
        // nodes without the registry, and actually load the result.
        let second = Server::start().await?;
        let receiver = Server::start().await?;
        for model in ["vector", "restored"] {
            let sharing = json!({"model":model});
            let a = s.post("/api/p2p/share", sharing.clone()).await?;
            let mut fetch = json!({"model":model,"tickets":[a["ticket"]],"stream":false});
            second.post("/api/p2p/fetch", fetch.clone()).await?;
            let b = second.post("/api/p2p/share", sharing).await?;
            fetch["tickets"] = json!([a["ticket"], b["ticket"]]);
            receiver.post("/api/p2p/fetch", fetch).await?;
            let state: Value =
                serde_json::from_str(&receiver.cli(&["p2p", "status", "--json"]).await?)?;
            assert_eq!(state["last"]["origin_bytes"], 0);
            assert_eq!(state["last"]["peers"], 2);
            assert_eq!(state["last"]["peer_bytes"], a["size"]);
            assert_eq!(state["last"]["digest"], a["digest"]);
            if model == "vector" {
                let result = receiver
                    .post("/api/embed", json!({"model":model,"input":"hello"}))
                    .await?;
                assert_eq!(result["embeddings"][0].as_array().unwrap().len(), 384);
            } else {
                let result = receiver
                    .post(
                        "/api/chat",
                        json!({"model":model,"messages":messages,"stream":false,"options":opts}),
                    )
                    .await?;
                assert!(
                    !result["message"]["content"]
                        .as_str()
                        .unwrap_or_default()
                        .is_empty()
                );
            }
            receiver.cli(&["rm", model]).await?;
            second.cli(&["rm", model]).await?;
            let state: Value =
                serde_json::from_str(&second.cli(&["p2p", "status", "--json"]).await?)?;
            assert_eq!(state["shares"], json!([]));
        }
    }
    s.cli(&["rm", "restored", "vector", "alias"]).await?;
    let left = s
        .client
        .get(format!("{}/api/tags", s.url))
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert_eq!(left["models"], json!([]));
    Ok(())
}
