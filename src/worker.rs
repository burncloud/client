//! Opt-in authenticated same-host Router worker. No remote administration.
//! A new process never restores shared consent from local intake defaults.
use crate::{
    api::{self, App},
    engine::{Engine, Event},
    store::{Model, Store, hash_file, normalize},
};
use anyhow::{Context, Result, bail, ensure};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime},
};
use subtle::ConstantTimeEq;
use tokio::{
    net::TcpListener,
    sync::{Mutex, RwLock},
};

const CHAT: &str = "/v1/chat/completions";

struct Config {
    port: u16,
    model: String,
    digest: String,
    key_hash: [u8; 32],
    max_tokens: u64,
}

fn config_value(name: &str) -> Result<Option<String>> {
    std::env::var_os(name)
        .map(|s| {
            s.into_string()
                .map_err(|_| anyhow::anyhow!("invalid {name}"))
        })
        .transpose()
}

fn read_key(path: &Path) -> Result<[u8; 32]> {
    let metadata = std::fs::symlink_metadata(path).context("invalid Worker key file")?;
    ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink(),
        "Worker key file must be regular"
    );
    let file = std::fs::File::open(path).context("cannot open Worker key file")?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= 4096,
        "invalid Worker key file length"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            metadata.permissions().mode() & 0o077 == 0,
            "Worker key file must be owner-only"
        );
    }
    let mut key = Vec::new();
    file.take(4097).read_to_end(&mut key)?;
    if key.ends_with(b"\n") {
        key.pop();
        if key.ends_with(b"\r") {
            key.pop();
        }
    }
    ensure!(
        (32..=256).contains(&key.len()) && key.iter().all(u8::is_ascii_graphic),
        "invalid Worker key"
    );
    Ok(Sha256::digest(&key).into())
}

impl Config {
    fn read() -> Result<Option<Self>> {
        let port = config_value("BURNCLOUD_WORKER_PORT")?;
        let model = config_value("BURNCLOUD_WORKER_MODEL")?;
        let digest = config_value("BURNCLOUD_WORKER_SHA256")?;
        let key = config_value("BURNCLOUD_WORKER_KEY_FILE")?;
        let max = config_value("BURNCLOUD_WORKER_MAX_TOKENS")?;
        if port.is_none() && model.is_none() && digest.is_none() && key.is_none() && max.is_none() {
            return Ok(None);
        }
        ensure!(
            !cfg!(windows),
            "Windows shared Worker requires verified owner-only ACLs; native Windows pilot is local-only"
        );
        let port = port
            .context("Worker requires BURNCLOUD_WORKER_PORT")?
            .parse()
            .context("invalid Worker port")?;
        let model = model.context("Worker requires BURNCLOUD_WORKER_MODEL")?;
        ensure!(
            normalize(&model)? == model,
            "Worker needs an exact canonical model name"
        );
        let digest = digest.context("Worker requires BURNCLOUD_WORKER_SHA256")?;
        let hex = digest
            .strip_prefix("sha256:")
            .context("Worker digest must use sha256: prefix")?;
        ensure!(
            hex.len() == 64
                && hex
                    .bytes()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "invalid Worker digest"
        );
        let key_hash = read_key(Path::new(
            &key.context("Worker requires BURNCLOUD_WORKER_KEY_FILE")?,
        ))?;
        let max_tokens = max
            .map_or(Ok(512), |s| s.parse())
            .context("invalid Worker token cap")?;
        ensure!(
            (1..=4096).contains(&max_tokens),
            "Worker token cap outside 1..4096"
        );
        Ok(Some(Self {
            port,
            model,
            digest,
            key_hash,
            max_tokens,
        }))
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: SystemTime,
}
async fn stamp(path: &Path) -> Result<Stamp> {
    let m = tokio::fs::symlink_metadata(path).await?;
    ensure!(
        m.is_file() && !m.file_type().is_symlink(),
        "Worker weight must be a regular file"
    );
    Ok(Stamp {
        len: m.len(),
        modified: m.modified()?,
    })
}

#[derive(Clone)]
struct Active {
    model: Model,
    stamp: Stamp,
    epoch: u64,
}
struct Inner {
    config: Config,
    store: Store,
    engine: Engine,
    active: RwLock<Option<Active>>,
    activation: Mutex<()>,
}
#[derive(Clone)]
pub struct Worker(Arc<Inner>);

fn error(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(json!({"error":{"message":message,"type":"invalid_request_error"}})),
    )
        .into_response()
}
fn unavailable() -> Response {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "shared Worker is not ready; explicit owner consent and verified resident model required",
    )
}

impl Worker {
    pub async fn bind(store: Store, engine: Engine) -> Result<Option<(TcpListener, Self)>> {
        let Some(config) = Config::read()? else {
            return Ok(None);
        };
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, config.port))
            .await
            .context("cannot bind Worker loopback port")?;
        Ok(Some((
            listener,
            Self(Arc::new(Inner {
                config,
                store,
                engine,
                active: RwLock::new(None),
                activation: Mutex::new(()),
            })),
        )))
    }
    pub fn router(&self) -> Router {
        Router::new()
            .route("/v1/models", get(models))
            .route(CHAT, post(chat))
            .fallback(|| async { error(StatusCode::NOT_FOUND, "unknown Worker endpoint") })
            .layer(DefaultBodyLimit::max(1024 * 1024))
            .layer(middleware::from_fn_with_state(self.clone(), authenticate))
            .layer(middleware::from_fn(api::local_only))
            .with_state(self.clone())
    }
    fn authorized(&self, headers: &HeaderMap) -> bool {
        authorized_hash(headers, &self.0.config.key_hash)
    }
    fn resident(&self, m: &Model) -> bool {
        self.0
            .engine
            .ps()
            .iter()
            .any(|v| v["name"] == m.name && v["digest"] == m.digest.trim_start_matches("sha256:"))
    }
    async fn current(&self) -> Result<Active> {
        let a = self
            .0
            .active
            .read()
            .await
            .clone()
            .context("Worker not activated")?;
        let gate = self.0.engine.admission();
        ensure!(gate.shared_ready(a.epoch), "Worker consent closed");
        let state = gate.snapshot();
        ensure!(state.queued < state.queue_capacity, "Worker queue full");
        let m = self.0.store.get(&self.0.config.model).await?;
        ensure!(
            serde_json::to_vec(&m)? == serde_json::to_vec(&a.model)?,
            "Worker manifest changed"
        );
        ensure!(
            stamp(&self.0.store.path(&m.digest)?).await? == a.stamp,
            "Worker weight changed"
        );
        ensure!(
            self.resident(&m) && gate.shared_ready(a.epoch),
            "Worker no longer ready"
        );
        Ok(a)
    }
    async fn activate(&self) -> Result<()> {
        let _serial = self
            .0
            .activation
            .try_lock()
            .context("Worker activation already running")?;
        let epoch = self.0.engine.admission().begin_shared_activation()?;
        *self.0.active.write().await = None;
        let m = self.0.store.get(&self.0.config.model).await?;
        ensure!(
            m.digest == self.0.config.digest,
            "Worker model digest differs from authorized pin"
        );
        let path = self.0.store.path(&m.digest)?;
        let before = stamp(&path).await?;
        ensure!(before.len == m.size, "Worker model size mismatch");
        let mut file = tokio::fs::File::open(&path).await?;
        let digest = format!("sha256:{:x}", hash_file(&mut file).await?.finalize());
        ensure!(
            digest == m.digest && stamp(&path).await? == before,
            "Worker model hash changed or invalid"
        );
        // Real bounded local warm-up, not a fabricated readiness flag.
        let mut out = self.0.engine.submit_activation(
            m.clone(),
            path.clone(),
            json!({"messages":[{"role":"user","content":"Say hello."}],
                    "options":{"num_predict":4},"keep_alive":"30m"}),
            epoch,
        )?;
        let done = tokio::time::timeout(Duration::from_secs(120), async {
            while let Some(event) = out.recv().await {
                match event {
                    Event::Done(v) => return Ok(v),
                    Event::Error(_) => bail!("Worker warm-up failed"),
                    Event::Text(_) => {}
                }
            }
            bail!("Worker warm-up interrupted")
        })
        .await
        .context("Worker warm-up timed out")??;
        ensure!(
            done["prompt_eval_count"].as_u64().unwrap_or(0) > 0
                && done["eval_count"].as_u64().unwrap_or(0) > 0,
            "Worker warm-up did not generate"
        );
        let current = self.0.store.get(&m.name).await?;
        ensure!(
            serde_json::to_vec(&current)? == serde_json::to_vec(&m)?
                && stamp(&path).await? == before
                && self.resident(&m),
            "Worker model changed during warm-up"
        );
        *self.0.active.write().await = Some(Active {
            model: m,
            stamp: before,
            epoch,
        });
        ensure!(
            self.0.engine.admission().finish_shared_activation(epoch),
            "Worker consent revoked during activation"
        );
        Ok(())
    }
    pub async fn owner_status(&self) -> Value {
        json!({"accepting_shared_work":self.0.engine.admission().snapshot().accepting_shared_work,
               "ready":self.current().await.is_ok(),"model":self.0.config.model,
               "scope":"authenticated loopback Worker only; closed on restart or local owner pause"})
    }
    pub async fn owner_set(&self, accept: bool) -> Response {
        if accept {
            if self.activate().await.is_err() {
                return unavailable();
            }
        } else {
            self.0.engine.admission().revoke_shared();
        }
        api::json(self.owner_status().await)
    }
}

fn authorized_hash(headers: &HeaderMap, key_hash: &[u8; 32]) -> bool {
    let mut h = headers.get_all(header::AUTHORIZATION).iter();
    let Some(raw) = h.next().and_then(|v| v.as_bytes().strip_prefix(b"Bearer ")) else {
        return false;
    };
    if h.next().is_some() || !(32..=256).contains(&raw.len()) {
        return false;
    }
    let hash: [u8; 32] = Sha256::digest(raw).into();
    bool::from(hash.ct_eq(key_hash))
}
async fn authenticate(State(worker): State<Worker>, req: Request, next: Next) -> Response {
    if !worker.authorized(req.headers()) {
        return error(StatusCode::UNAUTHORIZED, "Worker authentication required");
    }
    next.run(req).await
}
async fn models(State(worker): State<Worker>) -> Json<Value> {
    let ready = worker.current().await.is_ok();
    Json(
        json!({"object":"list","ready":ready,"data":if ready{json!([{"id":worker.0.config.model,"object":"model"}])}else{json!([])}}),
    )
}
fn checked_request(mut b: Value, model: &str, cap: u64) -> Result<Value> {
    let obj = b.as_object().context("expected JSON object")?;
    for k in obj.keys() {
        ensure!(
            matches!(
                k.as_str(),
                "model"
                    | "messages"
                    | "max_tokens"
                    | "max_completion_tokens"
                    | "stream"
                    | "stream_options"
                    | "service_tier"
                    | "temperature"
                    | "top_p"
                    | "seed"
                    | "stop"
                    | "presence_penalty"
                    | "frequency_penalty"
                    | "n"
            ),
            "unsupported Worker chat field"
        );
    }
    // Router's OpenAI adapter unconditionally forwards the default tier.
    // It has no effect on shared Worker scheduling; never accept privileged tiers.
    ensure!(
        obj.get("service_tier")
            .is_none_or(|tier| tier.as_str() == Some("default")),
        "Worker supports only default service tier"
    );
    ensure!(
        b["model"].as_str() == Some(model),
        "unexpected Worker alias"
    );
    let messages = b["messages"]
        .as_array()
        .context("messages must be an array")?;
    ensure!(
        (1..=64).contains(&messages.len()),
        "message count outside Worker bound"
    );
    for m in messages {
        ensure!(
            m.as_object().is_some_and(|o| o.len() == 2)
                && matches!(m["role"].as_str(), Some("system" | "user" | "assistant"))
                && m["content"].as_str().is_some_and(|s| !s.is_empty()),
            "Worker supports plain text messages only"
        );
    }
    ensure!(
        b["stream"].is_null() || b["stream"].is_boolean(),
        "invalid stream"
    );
    if !b["stream_options"].is_null() {
        ensure!(
            b["stream"] == true
                && b["stream_options"]
                    .as_object()
                    .is_some_and(|o| o.len() == 1)
                && b["stream_options"]["include_usage"].is_boolean(),
            "invalid stream_options"
        );
    }
    ensure!(
        b["max_tokens"].is_null() || b["max_completion_tokens"].is_null(),
        "ambiguous token limits"
    );
    let n = if !b["max_completion_tokens"].is_null() {
        &b["max_completion_tokens"]
    } else {
        &b["max_tokens"]
    };
    let n = if n.is_null() {
        cap
    } else {
        n.as_u64().context("invalid token limit")?
    };
    ensure!(n > 0 && n <= cap, "Worker token limit exceeded");
    b.as_object_mut().unwrap().remove("service_tier");
    b.as_object_mut().unwrap().remove("max_completion_tokens");
    b["max_tokens"] = json!(n);
    Ok(b)
}
async fn chat(State(worker): State<Worker>, raw: Bytes) -> Response {
    let b = match serde_json::from_slice(&raw)
        .ok()
        .and_then(|b| checked_request(b, &worker.0.config.model, worker.0.config.max_tokens).ok())
    {
        Some(b) => b,
        None => {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid or unsupported Worker chat request",
            );
        }
    };
    let Ok(a) = worker.current().await else {
        return unavailable();
    };
    let app = App {
        store: worker.0.store.clone(),
        engine: worker.0.engine.clone(),
        worker: None,
    };
    crate::protocol::infer_shared(app, a.model, b, &worker.0.config.model, a.epoch)
        .await
        .unwrap_or_else(|e| api::failure(CHAT, e))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Consent {
    pub accepting_shared_work: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_auth_requires_one_exact_bearer() {
        let token = "a".repeat(64);
        let expected: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        let mut headers = HeaderMap::new();
        assert!(!authorized_hash(&headers, &expected));
        headers.insert(header::AUTHORIZATION, "Bearer short".parse().unwrap());
        assert!(!authorized_hash(&headers, &expected));
        let valid = format!("Bearer {token}");
        headers.insert(header::AUTHORIZATION, valid.parse().unwrap());
        assert!(authorized_hash(&headers, &expected));
        headers.append(header::AUTHORIZATION, valid.parse().unwrap());
        assert!(!authorized_hash(&headers, &expected));
    }

    #[test]
    fn shared_input_cap_and_no_native_or_management_parameters() {
        let model = "worker-chat:latest";
        let b = json!({"model":model,"messages":[{"role":"user","content":"hello"}]});
        assert_eq!(
            checked_request(b.clone(), model, 32).unwrap()["max_tokens"],
            32
        );
        let mut bad = b.clone();
        bad["max_tokens"] = json!(33);
        assert!(checked_request(bad, model, 32).is_err());
        let mut bad = b.clone();
        bad["options"] = json!({"num_gpu":10000});
        assert!(checked_request(bad, model, 32).is_err());
        let mut bad = b.clone();
        bad["model"] = json!("other:latest");
        assert!(checked_request(bad, model, 32).is_err());
        let mut bad = b;
        bad["max_tokens"] = json!(1);
        bad["max_completion_tokens"] = json!(1);
        assert!(checked_request(bad, model, 32).is_err());
    }

    #[test]
    fn router_default_service_tier_is_allowed_without_privilege() {
        let model = "router-contract:latest";
        let b = json!({"model":model,"messages":[{"role":"user","content":"hello"}],
                       "max_tokens":16,"stream":false,"service_tier":"default"});
        let accepted = checked_request(b.clone(), model, 64).unwrap();
        assert!(accepted.get("service_tier").is_none());
        assert_eq!(accepted["max_tokens"], 16);
        for tier in [
            json!("priority"),
            json!("flex"),
            json!("auto"),
            json!(null),
            json!(false),
        ] {
            let mut wrong = b.clone();
            wrong["service_tier"] = tier;
            assert!(checked_request(wrong, model, 64).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn key_file_permissions_and_symlink_are_rejected() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let tmp = tempfile::tempdir()?;
        let key = tmp.path().join("key");
        std::fs::write(&key, "z".repeat(64))?;
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644))?;
        assert!(read_key(&key).is_err());
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600))?;
        assert!(read_key(&key).is_ok());
        let link = tmp.path().join("link");
        symlink(&key, &link)?;
        assert!(read_key(&link).is_err());
        Ok(())
    }
}
