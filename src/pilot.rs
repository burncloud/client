//! Opt-in, loopback-only, synthetic CPU sharing pilot. The coordinator observes
//! token counts; providers are not independently attested. Credits have no cash
//! value. A separately retained root is required to verify the ledger.
use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use clap::{Args, Subcommand};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, OpenOptions},
    io::{Read, Write},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::Mutex;

const PROFILE: crate::hardware::Profile = crate::hardware::PROFILES[0];
const MODEL: &str = PROFILE.model;
const PROMPT: &str = "What is the capital of France?";
const INITIAL: u64 = 10_000;
const MAX_ATTEMPTS: usize = 100;
const RESERVE: u64 = 512;
const SCOPE: &str =
    "local synthetic CPU test credits only; not money, provider attestation or notarization";

#[derive(Subcommand)]
pub(crate) enum PilotCommand {
    /// Serve the fixed synthetic workload using two or more explicitly granted local nodes
    Serve(Serve),
    /// Verify an exported ledger with an independently retained root
    Verify {
        #[arg(long)]
        ledger: PathBuf,
        #[arg(long)]
        expected_root: String,
    },
}

#[derive(Args)]
pub(crate) struct Serve {
    #[arg(long, required = true, num_args = 1)]
    node: Vec<String>,
    #[arg(long, default_value = "127.0.0.1:0")]
    listen: SocketAddr,
    /// Pinned SHA-256 of the installed starter, including or excluding sha256:
    #[arg(long)]
    sha256: String,
    /// Create this new file; an existing ledger is never overwritten or resumed
    #[arg(long)]
    ledger: PathBuf,
    #[arg(long, required = true)]
    authorized_nonproduction: bool,
}

fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn valid_hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn valid_key(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn node_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw)?;
    let ip: IpAddr = url
        .host_str()
        .context("node requires a host")?
        .trim_matches(['[', ']'])
        .parse()
        .context("use an explicit loopback IP")?;
    ensure!(
        ip.is_loopback()
            && url.scheme() == "http"
            && url.port_or_known_default().is_some_and(|p| p != 0)
            && url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none(),
        "node must be an explicit loopback HTTP endpoint without credentials"
    );
    Ok(url)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Payload {
    Genesis {
        model: String,
        model_digest: String,
        initial_credits: u64,
        providers: Vec<String>,
    },
    Receipt {
        sequence: usize,
        previous_hash: String,
        request_id: String,
        provider: String,
        input_tokens: u64,
        output_tokens: u64,
        credits: u64,
        result_sha256: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    payload: Payload,
    hash: String,
}

impl Record {
    fn new(payload: Payload) -> Result<Self> {
        let hash = hash(&serde_json::to_vec(&payload)?);
        Ok(Self { payload, hash })
    }
}

#[derive(Debug, Serialize)]
struct Account {
    root: String,
    receipt_count: usize,
    consumer: u64,
    providers: BTreeMap<String, u64>,
    #[serde(skip)]
    seen: BTreeSet<String>,
}

impl Account {
    fn genesis(record: &Record) -> Result<Self> {
        ensure!(
            Record::new(record.payload.clone())?.hash == record.hash,
            "invalid genesis hash"
        );
        let Payload::Genesis {
            model,
            model_digest,
            initial_credits,
            providers,
        } = &record.payload
        else {
            anyhow::bail!("missing genesis");
        };
        ensure!(
            model == MODEL
                && model_digest.strip_prefix("sha256:") == Some(PROFILE.sha256)
                && *initial_credits == INITIAL
                && (2..=8).contains(&providers.len()),
            "invalid genesis"
        );
        let accounts: BTreeMap<_, _> = providers.iter().map(|p| (p.clone(), 0)).collect();
        ensure!(
            accounts.len() == providers.len()
                && providers
                    .iter()
                    .enumerate()
                    .all(|(i, p)| *p == format!("node-{}", i + 1)),
            "invalid providers"
        );
        Ok(Self {
            root: record.hash.clone(),
            receipt_count: 0,
            consumer: INITIAL,
            providers: accounts,
            seen: BTreeSet::new(),
        })
    }

    fn apply(&mut self, record: &Record) -> Result<()> {
        let Payload::Receipt {
            sequence,
            previous_hash,
            request_id,
            provider,
            input_tokens,
            output_tokens,
            credits,
            result_sha256,
        } = &record.payload
        else {
            anyhow::bail!("unexpected genesis");
        };
        ensure!(
            Record::new(record.payload.clone())?.hash == record.hash
                && previous_hash == &self.root
                && *sequence == self.receipt_count + 1
                && self.receipt_count < MAX_ATTEMPTS
                && valid_key(request_id)
                && !self.seen.contains(request_id)
                && *input_tokens > 0
                && *output_tokens > 0
                && input_tokens.checked_add(*output_tokens) == Some(*credits)
                && *credits <= RESERVE
                && *credits <= self.consumer
                && valid_hash(result_sha256),
            "invalid receipt or credit"
        );
        let balance = self
            .providers
            .get_mut(provider)
            .context("unknown provider")?;
        *balance += credits;
        self.consumer -= credits;
        self.seen.insert(request_id.clone());
        self.root.clone_from(&record.hash);
        self.receipt_count += 1;
        Ok(())
    }
}

fn verify_file(path: &Path, trusted_root: &str) -> Result<Account> {
    ensure!(
        valid_hash(trusted_root),
        "expected root must be a lowercase SHA-256"
    );
    let file = File::open(path)?;
    ensure!(
        file.metadata()?.is_file() && file.metadata()?.len() <= 1_000_000,
        "invalid ledger file"
    );
    let mut content = String::new();
    file.take(1_000_001).read_to_string(&mut content)?;
    ensure!(
        content.len() <= 1_000_000 && content.ends_with('\n'),
        "invalid ledger length or incomplete final record"
    );
    let mut lines = content.lines();
    let first: Record = serde_json::from_str(lines.next().context("empty ledger")?)?;
    let mut account = Account::genesis(&first)?;
    for line in lines {
        let row = serde_json::from_str(line)?;
        account.apply(&row)?;
    }
    ensure!(
        account.root == trusted_root,
        "ledger does not match the separately retained root"
    );
    ensure!(
        account.consumer + account.providers.values().sum::<u64>() == INITIAL,
        "credit imbalance"
    );
    Ok(account)
}

fn append(file: &mut File, record: &Record) -> Result<()> {
    serde_json::to_writer(&mut *file, record)?;
    file.write_all(b"\n")?;
    file.sync_data()?;
    Ok(())
}

struct Pilot {
    client: Client,
    nodes: Vec<Url>,
    model_digest: String,
    state: Mutex<Dispatch>,
}
struct Dispatch {
    ledger: File,
    account: Account,
    next: usize,
    attempts: BTreeSet<String>,
    poisoned: bool,
}

async fn response_json(mut res: reqwest::Response) -> Result<Value> {
    ensure!(
        res.status().is_success(),
        "node returned an unsuccessful status"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = res.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= 64 * 1024,
            "node response exceeds pilot bounds"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&bytes)?)
}

impl Pilot {
    async fn ready(&self, node: &Url) -> Result<()> {
        let r = response_json(
            self.client
                .get(node.join("api/runtime")?)
                .timeout(Duration::from_secs(3))
                .send()
                .await?,
        )
        .await?;
        ensure!(
            r["runtime"] == "burncloud-node"
                && r["inference"] == true
                && r["gpu_offload_supported"] == false,
            "not a CPU-only inference node"
        );
        // The owner can stop intake while the process remains alive. This
        // version requires an explicit admission response, never infers
        // admission from runtime liveness or an unsupported endpoint.
        let admission = response_json(
            self.client
                .get(node.join("api/admission")?)
                .timeout(Duration::from_secs(3))
                .send()
                .await?,
        )
        .await?;
        ensure!(
            admission["state"]["accepting_new_work"] == true,
            "owner has closed node intake or admission state is unknown"
        );
        let r = response_json(
            self.client
                .post(node.join("api/verify")?)
                .json(&json!({"model":MODEL}))
                .timeout(Duration::from_secs(10))
                .send()
                .await?,
        )
        .await?;
        ensure!(
            r["verified"] == true
                && r["model"] == MODEL
                && r["digest"] == self.model_digest
                && r["size"].as_u64() == Some(PROFILE.bytes),
            "starter identity mismatch"
        );
        Ok(())
    }

    async fn infer(&self, node: &Url) -> Result<Value> {
        let r = response_json(
            self.client
                .post(node.join("api/generate")?)
                .json(
                    &json!({"model":MODEL,"expected_digest":self.model_digest,"prompt":PROMPT,
                         "stream":false,"keep_alive":"5m","options":{"num_gpu":0,"temperature":0,
                            "num_predict":16,"num_ctx":2048,"num_thread":1}}),
                )
                .timeout(Duration::from_secs(120))
                .send()
                .await?,
        )
        .await?;
        ensure!(
            r["done"] == true && r["response"].as_str().is_some_and(|s| s.contains("Paris")),
            "not a successful synthetic inference result"
        );
        Ok(r)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Generate {
    model: String,
    prompt: String,
    stream: bool,
}

fn error(code: StatusCode, message: &str) -> Response {
    (code, Json(json!({"error":message}))).into_response()
}

async fn generate(
    State(pilot): State<Arc<Pilot>>,
    headers: HeaderMap,
    Json(body): Json<Generate>,
) -> Response {
    if body.model != MODEL || body.prompt != PROMPT || body.stream {
        return error(
            StatusCode::BAD_REQUEST,
            "only the fixed synthetic CPU pilot request is accepted",
        );
    }
    let Some(key) = headers
        .get("idempotency-key")
        .and_then(|h| h.to_str().ok())
        .filter(|s| valid_key(s))
    else {
        return error(StatusCode::BAD_REQUEST, "valid Idempotency-Key required");
    };
    let Ok(mut state) = pilot.state.try_lock() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "pilot busy");
    };
    if state.poisoned {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "pilot ledger stopped after a write failure",
        );
    }
    if state.attempts.contains(key) {
        return error(StatusCode::CONFLICT, "duplicate task not re-executed");
    }
    if state.account.consumer < RESERVE || state.attempts.len() >= MAX_ATTEMPTS {
        return error(StatusCode::TOO_MANY_REQUESTS, "test-only quota exhausted");
    }
    for offset in 0..pilot.nodes.len() {
        let i = (state.next + offset) % pilot.nodes.len();
        let node = &pilot.nodes[i];
        if pilot.ready(node).await.is_err() {
            continue;
        }
        // Mark before contacting the node. No post-dispatch retries, even if
        // an HTTP response is lost, the client disconnects, or inference fails.
        state.attempts.insert(key.to_owned());
        let Ok(result) = pilot.infer(node).await else {
            return error(
                StatusCode::BAD_GATEWAY,
                "ambiguous or failed inference; no receipt or retry",
            );
        };
        let (Some(input), Some(output), Some(text)) = (
            result["prompt_eval_count"].as_u64(),
            result["eval_count"].as_u64(),
            result["response"].as_str(),
        ) else {
            return error(
                StatusCode::BAD_GATEWAY,
                "missing measured token counts; no receipt or retry",
            );
        };
        let Some(credits) = input.checked_add(output) else {
            return error(
                StatusCode::BAD_GATEWAY,
                "invalid measured token counts; no receipt or retry",
            );
        };
        if input == 0 || output == 0 || credits > RESERVE {
            return error(
                StatusCode::BAD_GATEWAY,
                "invalid measured token counts; no receipt or retry",
            );
        }
        let provider = format!("node-{}", i + 1);
        let Ok(record) = Record::new(Payload::Receipt {
            sequence: state.account.receipt_count + 1,
            previous_hash: state.account.root.clone(),
            request_id: key.into(),
            provider,
            input_tokens: input,
            output_tokens: output,
            credits,
            result_sha256: hash(text.as_bytes()),
        }) else {
            return error(StatusCode::INTERNAL_SERVER_ERROR, "receipt encoding failed");
        };
        // Apply in memory first, then durably append. If either operation fails,
        // the pilot refuses further service rather than reusing quota.
        if state.account.apply(&record).is_err() || append(&mut state.ledger, &record).is_err() {
            state.poisoned = true;
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "ledger stopped; no successful receipt",
            );
        }
        state.next = (i + 1) % pilot.nodes.len();
        return Json(json!({"response":text,"receipt":record,"scope":SCOPE})).into_response();
    }
    error(StatusCode::SERVICE_UNAVAILABLE, "no ready local test nodes")
}

async fn status(State(pilot): State<Arc<Pilot>>) -> Response {
    let Ok(state) = pilot.state.try_lock() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "pilot busy");
    };
    if state.poisoned {
        return error(StatusCode::SERVICE_UNAVAILABLE, "pilot ledger stopped");
    }
    Json(json!({"scope":SCOPE,"model":MODEL,"model_digest":pilot.model_digest,"ledger":state.account})).into_response()
}

impl PilotCommand {
    pub(crate) async fn execute(self) -> Result<()> {
        match self {
            Self::Verify {
                ledger,
                expected_root,
            } => {
                let account = verify_file(&ledger, &expected_root)?;
                println!(
                    "{}",
                    json!({"scope":SCOPE,"verified":true,"ledger":account})
                );
                Ok(())
            }
            Self::Serve(args) => args.run().await,
        }
    }
}
impl Serve {
    async fn run(self) -> Result<()> {
        ensure!(
            self.authorized_nonproduction
                && self.listen.ip().is_loopback()
                && (2..=8).contains(&self.node.len()),
            "explicit local nonproduction authorization and 2–8 nodes required"
        );
        let nodes = self
            .node
            .iter()
            .map(|n| node_url(n))
            .collect::<Result<Vec<_>>>()?;
        ensure!(
            nodes.iter().map(Url::as_str).collect::<BTreeSet<_>>().len() == nodes.len(),
            "duplicate node"
        );
        let digest = self.sha256.strip_prefix("sha256:").unwrap_or(&self.sha256);
        ensure!(
            digest == PROFILE.sha256,
            "pilot requires the exact pinned starter SHA-256"
        );
        let model_digest = format!("sha256:{digest}");
        let genesis = Record::new(Payload::Genesis {
            model: MODEL.into(),
            model_digest: model_digest.clone(),
            initial_credits: INITIAL,
            providers: (1..=nodes.len()).map(|i| format!("node-{i}")).collect(),
        })?;
        let client = Client::builder()
            .no_proxy()
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(2))
            .build()?;
        let listener = tokio::net::TcpListener::bind(self.listen).await?;
        let mut open = OpenOptions::new();
        open.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open.mode(0o600);
        }
        let ledger = open.open(&self.ledger)?;
        let pilot = Arc::new(Pilot {
            client,
            nodes,
            model_digest,
            state: Mutex::new(Dispatch {
                ledger,
                account: Account::genesis(&genesis)?,
                next: 0,
                attempts: BTreeSet::new(),
                poisoned: false,
            }),
        });
        for node in &pilot.nodes {
            pilot
                .ready(node)
                .await
                .context("each opted-in node must be ready before starting")?;
        }
        append(&mut pilot.state.lock().await.ledger, &genesis)?;
        let app = Router::new()
            .route("/api/generate", post(generate))
            .route("/api/pilot/status", get(status))
            .layer(DefaultBodyLimit::max(4096))
            .layer(middleware::from_fn(crate::api::local_only))
            .with_state(pilot);
        eprintln!(
            "BurnCloud synthetic pilot http://{}",
            listener.local_addr()?
        );
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = tokio::signal::ctrl_c().await;
            })
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn endpoints_are_loopback_and_explicit() {
        assert!(node_url("http://127.0.0.1:1234").is_ok());
        assert!(node_url("http://[::1]:1234").is_ok());
        for bad in [
            "http://localhost:1234",
            "http://0.0.0.0:1234",
            "http://127.0.0.1:0",
            "https://127.0.0.1:1234",
            "http://a@127.0.0.1:1234",
            "http://127.0.0.1:1234/a",
            "http://127.0.0.1:1234/?q=1",
            "http://127.0.0.1:1234/#x",
        ] {
            assert!(node_url(bad).is_err(), "{bad}");
        }
    }
    #[test]
    fn ledger_conservation_and_pinned_root() -> Result<()> {
        let genesis = Record::new(Payload::Genesis {
            model: MODEL.into(),
            model_digest: format!("sha256:{}", PROFILE.sha256),
            initial_credits: INITIAL,
            providers: vec!["node-1".into(), "node-2".into()],
        })?;
        let mut account = Account::genesis(&genesis)?;
        let receipt = Record::new(Payload::Receipt {
            sequence: 1,
            previous_hash: genesis.hash.clone(),
            request_id: "example".into(),
            provider: "node-1".into(),
            input_tokens: 20,
            output_tokens: 12,
            credits: 32,
            result_sha256: "b".repeat(64),
        })?;
        account.apply(&receipt)?;
        assert_eq!(account.consumer, INITIAL - 32);
        assert_eq!(account.providers["node-1"], 32);
        assert!(account.apply(&receipt).is_err());
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("ledger.ndjson");
        let mut file = File::create(&path)?;
        append(&mut file, &genesis)?;
        append(&mut file, &receipt)?;
        assert_eq!(verify_file(&path, &receipt.hash)?.consumer, INITIAL - 32);
        assert!(verify_file(&path, &genesis.hash).is_err());
        Ok(())
    }
}
