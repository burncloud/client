//! Management endpoints and local HTTP boundary.
#[cfg(feature = "inference")]
use crate::{engine::Engine, prompt, protocol};
use crate::{
    modelfile, options,
    store::{Model, Store, normalize},
};
use anyhow::{Context, Result, bail, ensure};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderMap, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{delete, get, head, post},
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

#[derive(Clone)]
pub struct App {
    pub store: Store,
    #[cfg(feature = "inference")]
    pub engine: Engine,
    #[cfg(feature = "inference")]
    pub worker: Option<crate::worker::Worker>,
}

pub fn router(
    store: Store,
    #[cfg(feature = "inference")] engine: Engine,
    #[cfg(feature = "inference")] worker: Option<crate::worker::Worker>,
) -> Router {
    #[cfg(feature = "inference")]
    let gpu_offload_supported = engine.supports_gpu_offload();
    #[cfg(not(feature = "inference"))]
    let gpu_offload_supported = false;
    let mut app = Router::new()
        .route("/", get(|| async { "BurnCloud Node is running" }))
        .route("/ui", get(ui))
        .route("/ui/", get(ui))
        .route(
            "/api/version",
            get(|| async { Json(json!({"version":env!("CARGO_PKG_VERSION")})) }),
        )
        .route(
            "/api/runtime",
            get(move || async move {
                Json(json!({"runtime":"burncloud-node","product":"BurnCloud Node","version":env!("CARGO_PKG_VERSION"),
                "inference":cfg!(feature="inference"),"gpu_offload_supported":gpu_offload_supported}))
            }),
        )
        .route(
            "/api/recommendations",
            get(move || async move { Json(crate::hardware::snapshot(Some(gpu_offload_supported)).await) }),
        )
        .route("/api/tags", get(list))
        .route("/api/ps", get(ps))
        .route(
            "/api/p2p",
            get(|State(app): State<App>| async move { json(app.store.network.status()) }),
        )
        .route("/v1/models", get(list))
        .route("/v1/models/{*name}", get(model_info))
        .route("/api/import", post(import))
        .route("/api/blobs/{digest}", head(exists).post(upload))
        .route("/api/delete", delete(request));
    for path in [
        "/api/p2p/add",
        "/api/p2p/remove",
        "/api/p2p/share",
        "/api/p2p/unshare",
        "/api/p2p/fetch",
        "/api/show",
        "/api/verify",
        "/api/copy",
        "/api/create",
        "/api/pull",
        "/api/push",
        "/api/generate",
        "/api/chat",
        "/api/embed",
        "/api/embeddings",
        "/v1/chat/completions",
        "/v1/completions",
        "/v1/embeddings",
        "/v1/responses",
        "/v1/messages",
    ] {
        app = app.route(path, post(request));
    }
    #[cfg(feature = "inference")]
    {
        app = app.route("/api/admission", get(admission_status).post(admission_set));
        if worker.is_some() {
            app = app.route("/api/worker/consent", get(worker_status).post(worker_set));
        }
    }
    app.fallback(|| async {
        (
            StatusCode::NOT_FOUND,
            Json(json!({"error":"unknown endpoint"})),
        )
    })
    .layer(DefaultBodyLimit::max(8 * 1024 * 1024))
    .layer(middleware::from_fn(local_only))
    .with_state(App {
        store,
        #[cfg(feature = "inference")]
        engine,
        #[cfg(feature = "inference")]
        worker,
    })
}

pub(crate) async fn local_only(req: Request, next: Next) -> Response {
    let authority = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .or_else(|| req.uri().authority().map(|a| a.as_str()))
        .unwrap_or_default();
    let local = authority
        .parse::<axum::http::uri::Authority>()
        .ok()
        .is_some_and(|a| {
            let host = a.host().trim_matches(['[', ']']);
            host.eq_ignore_ascii_case("localhost")
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        });
    let same_origin = req
        .headers()
        .get(header::ORIGIN)
        .is_none_or(|o| o.to_str().is_ok_and(|s| s == format!("http://{authority}")));
    if !local
        || !same_origin
        || req
            .headers()
            .get("sec-fetch-site")
            .is_some_and(|s| s == "cross-site")
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error":"only same-origin loopback requests are accepted"})),
        )
            .into_response();
    }
    next.run(req).await
}

async fn ui() -> impl IntoResponse {
    (
        [
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; base-uri 'none'; connect-src 'self'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src 'self' data:; frame-ancestors 'none'",
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        Html(include_str!("index.html")),
    )
}

#[cfg(feature = "inference")]
fn admission_json(state: crate::admission::State) -> Value {
    json!({
        "state": state,
        "drained": !state.accepting_new_work && state.queued == 0 && state.active == 0,
        "scope": "worker inference and preload only; not GPU memory release or physical utilization"
    })
}

#[cfg(feature = "inference")]
async fn admission_status(State(app): State<App>) -> Json<Value> {
    Json(admission_json(app.engine.admission().snapshot()))
}

#[cfg(feature = "inference")]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AdmissionRequest {
    accepting_new_work: bool,
}

#[cfg(feature = "inference")]
async fn admission_set(State(app): State<App>, Json(body): Json<AdmissionRequest>) -> Json<Value> {
    Json(admission_json(
        app.engine
            .admission()
            .set_accepting(body.accepting_new_work),
    ))
}

#[cfg(feature = "inference")]
async fn worker_status(State(app): State<App>) -> Response {
    match app.worker {
        Some(w) => json(w.owner_status().await),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
#[cfg(feature = "inference")]
async fn worker_set(State(app): State<App>, Json(body): Json<crate::worker::Consent>) -> Response {
    match app.worker {
        Some(w) => w.owner_set(body.accepting_shared_work).await,
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

pub(crate) fn failure(path: &str, e: anyhow::Error) -> Response {
    #[cfg(feature = "inference")]
    let draining = e.downcast_ref::<crate::admission::Draining>().is_some()
        || e.downcast_ref::<crate::admission::SharedClosed>().is_some();
    #[cfg(not(feature = "inference"))]
    let draining = false;
    let status = if e
        .downcast_ref::<std::io::Error>()
        .is_some_and(|v| v.kind() == std::io::ErrorKind::NotFound)
    {
        StatusCode::NOT_FOUND
    } else if draining || e.to_string().contains("queue unavailable") {
        StatusCode::SERVICE_UNAVAILABLE
    } else if e.downcast_ref::<reqwest::Error>().is_some() {
        StatusCode::BAD_GATEWAY
    } else {
        StatusCode::BAD_REQUEST
    };
    let msg = format!("{e:#}");
    let error = match path {
        "/v1/messages" => {
            json!({"type":"error","error":{"type":"invalid_request_error","message":msg}})
        }
        p if p.starts_with("/v1/") => {
            json!({"error":{"message":msg,"type":"invalid_request_error","param":null,"code":null}})
        }
        _ if draining => json!({"error":msg,"code":"node_draining"}),
        _ => json!({"error":msg}),
    };
    (status, Json(error)).into_response()
}
pub fn json(v: Value) -> Response {
    Json(v).into_response()
}
pub fn frames(sse: bool, body: Body) -> Response {
    let ty = if sse {
        "text/event-stream"
    } else {
        "application/x-ndjson"
    };
    (
        [
            (header::CONTENT_TYPE, ty),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
        .into_response()
}

fn summary(m: &Model, openai: bool) -> Value {
    if openai {
        let created = crate::time_compat::parse_created(&m.modified_at);
        json!({"id":m.name,"object":"model","created":created,"owned_by":m.name.split_once('/').map_or("library",|(owner,_)|owner)})
    } else {
        json!({"model":m.name,"name":m.name,"modified_at":m.modified_at,"size":m.size,
            "digest":m.digest.trim_start_matches("sha256:"),"details":m.details})
    }
}
async fn list(State(app): State<App>, uri: Uri) -> Response {
    let openai = uri.path().starts_with("/v1/");
    match app.store.list().await {
        Err(e) => failure(uri.path(), e),
        Ok(models) => {
            let records: Vec<_> = models.iter().map(|m| summary(m, openai)).collect();
            json(if openai {
                json!({"object":"list","data":records})
            } else {
                json!({"models":records,"inference":cfg!(feature="inference"),"registry":app.store.registry_enabled()})
            })
        }
    }
}
async fn model_info(State(app): State<App>, Path(name): Path<String>) -> Response {
    match app.store.get(&name).await {
        Ok(m) => json(summary(&m, true)),
        Err(e) => failure("/v1/models", e),
    }
}
async fn ps(State(app): State<App>) -> Response {
    #[cfg(feature = "inference")]
    {
        json(json!({"models":app.engine.ps()}))
    }
    #[cfg(not(feature = "inference"))]
    {
        let _ = app;
        json(json!({"models":[]}))
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Import {
    model: String,
    sha256: Option<String>,
}

async fn import(
    State(app): State<App>,
    Query(q): Query<Import>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    if headers
        .get(header::CONTENT_LENGTH)
        .and_then(|s| s.to_str().ok()?.parse::<u64>().ok())
        .is_some_and(|size| size > 1 << 40)
    {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    let Ok(_slot) = SLOTS.try_acquire() else {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"error":"two imports already active"})),
        )
            .into_response();
    };
    match app.store.import(&q.model, q.sha256.as_deref(), body).await {
        Ok(v) => json(v),
        Err(e) => failure("/api/import", e),
    }
}

async fn exists(State(app): State<App>, Path(digest): Path<String>) -> StatusCode {
    match app.store.path(&digest) {
        Ok(p) if p.is_file() => StatusCode::OK,
        Ok(_) => StatusCode::NOT_FOUND,
        Err(_) => StatusCode::BAD_REQUEST,
    }
}
async fn upload(
    State(app): State<App>,
    Path(digest): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
        .is_some_and(|n| n > 1 << 40)
    {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    match app.store.upload(&digest, body).await {
        Ok(()) => StatusCode::CREATED.into_response(),
        Err(e) => failure("/api/blobs", e),
    }
}

fn show(m: Model) -> Value {
    let file = modelfile::render(&m);
    let params = file
        .lines()
        .filter_map(|l| l.strip_prefix("PARAMETER "))
        .collect::<Vec<_>>()
        .join("\n");
    #[cfg(not(feature = "inference"))]
    let capabilities = json!([]);
    #[cfg(feature = "inference")]
    let capabilities = if prompt::embedding_only(&m) {
        json!(["embedding"])
    } else {
        json!(["completion", "tools"])
    };
    json!({"modelfile":file,"parameters":params,"template":m.template,"system":m.system,
        "license":m.license,"messages":m.messages,"details":m.details,"model_info":m.model_info,
        "modified_at":m.modified_at,"capabilities":capabilities})
}

fn field<'a>(body: &'a Value, name: &str) -> Result<&'a str> {
    body[name]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .with_context(|| format!("missing {name}"))
}
async fn request(State(app): State<App>, uri: Uri, raw: Bytes) -> Response {
    // Ollama clients commonly send curl -d without an application/json Content-Type.
    let result = async {
        let b: Value = serde_json::from_slice(&raw).context("invalid JSON request")?;
        ensure!(b.is_object(), "expected a JSON object");
        ensure!(
            b["stream"].is_null() || b["stream"].is_boolean(),
            "stream must be a boolean"
        );
        dispatch(app, uri.path(), b).await
    }
    .await;
    result.unwrap_or_else(|e| failure(uri.path(), e))
}

async fn dispatch(app: App, path: &str, b: Value) -> Result<Response> {
    let s = &app.store;
    if path.starts_with("/api/p2p/") {
        match path {
            "/api/p2p/share" => return Ok(json(s.network.share(s, field(&b, "model")?).await?)),
            "/api/p2p/unshare" => s.network.unshare(field(&b, "model")?).await?,
            "/api/p2p/add" => s.network.add(&b["tickets"]).await?,
            "/api/p2p/remove" => s.network.remove(field(&b, "id")?).await?,
            "/api/p2p/fetch" => {
                return transfer(s.clone(), normalize(field(&b, "model")?)?, path, b).await;
            }
            _ => bail!("unknown peer operation"),
        }
        return Ok(json(json!({"status":"success"})));
    }
    if path == "/api/copy" {
        s.copy(field(&b, "source")?, field(&b, "destination")?)
            .await?;
        return Ok(json(json!({})));
    }
    let name = field(&b, "model")
        .or_else(|_| field(&b, "name"))
        .context("model is required")?
        .to_owned();
    normalize(&name)?;
    match path {
        "/api/show" => Ok(json(show(s.get(&name).await?))),
        "/api/verify" => crate::verification::verify(s, &name).await,
        "/api/delete" => {
            #[cfg(feature = "inference")]
            let model = s.get(&name).await?;
            #[cfg(feature = "inference")]
            if app.engine.ps().iter().any(|m| m["name"] == model.name) {
                let p = s.path(&model.digest)?;
                let mut out = app
                    .engine
                    .submit(model, p, json!({"keep_alive":0}), false)?;
                if let Some(crate::engine::Event::Error(e)) = out.recv().await {
                    bail!("{e}");
                }
            }
            s.remove(&name).await?;
            Ok(json(json!({})))
        }
        "/api/create" => create(s, &name, &b).await,
        "/api/pull" | "/api/push" => {
            ensure!(
                b["if_missing"].is_null() || b["if_missing"].is_boolean(),
                "if_missing must be a boolean"
            );
            ensure!(
                b["insecure"] != true,
                "configure an explicit server-side registry"
            );
            ensure!(
                b["p2p"].is_null() || b["p2p"].is_boolean(),
                "p2p must be a boolean"
            );
            ensure!(
                b["p2p"] != false || b["tickets"].is_null() || b["tickets"] == json!([]),
                "cannot supply tickets with p2p disabled"
            );
            if !b["url"].is_null() || !b["digest"].is_null() {
                ensure!(
                    path == "/api/pull" && b["tickets"].is_null() && b["p2p"] != true,
                    "direct download cannot be combined with registry push or peers"
                );
                field(&b, "url")?;
                field(&b, "digest")?;
            }
            transfer(s.clone(), name, path, b).await
        }
        _ => {
            #[cfg(feature = "inference")]
            {
                let m = s.get(&name).await?;
                if matches!(
                    path,
                    "/api/generate" | "/api/chat" | "/api/embed" | "/api/embeddings"
                ) && !b["expected_digest"].is_null()
                    && b["expected_digest"].as_str() != Some(m.digest.as_str())
                {
                    return Ok(crate::verification::changed());
                }
                protocol::infer(app, m, path, b, &name).await
            }
            #[cfg(not(feature = "inference"))]
            {
                bail!("this peer-only build has no inference engine")
            }
        }
    }
}

async fn create(s: &Store, name: &str, b: &Value) -> Result<Response> {
    for k in [
        "quantize",
        "quantization",
        "adapters",
        "remote_host",
        "remote_model",
    ] {
        ensure!(b[k].is_null(), "unsupported create field: {k}");
    }
    let mut m = match (b["from"].as_str(), b["files"].as_object()) {
        (Some(src), None) => s.get(src).await?,
        (None, Some(files)) if files.len() == 1 => {
            let digest = files
                .values()
                .next()
                .and_then(Value::as_str)
                .context("missing file digest")?;
            let mut blob = tokio::fs::File::open(s.path(digest)?)
                .await
                .context("upload the blob before creating a model")?;
            use sha2::Digest;
            ensure!(
                format!(
                    "sha256:{:x}",
                    crate::store::hash_file(&mut blob).await?.finalize()
                ) == digest,
                "cached blob SHA-256 mismatch. Re-upload the file before creating a model"
            );
            Model {
                digest: digest.into(),
                ..Model::default()
            }
        }
        _ => bail!("use from with an existing model, or files with one uploaded GGUF digest"),
    };
    if !b["expected_digest"].is_null() && b["expected_digest"].as_str() != Some(&m.digest) {
        return Ok(crate::verification::changed());
    }
    m.name = name.into();
    for (key, target) in [("system", &mut m.system), ("template", &mut m.template)] {
        if let Some(x) = b.get(key).filter(|v| !v.is_null()) {
            *target = x
                .as_str()
                .with_context(|| format!("{key} must be a string"))?
                .into();
        }
    }
    if let Some(x) = b.get("license").filter(|v| !v.is_null()) {
        m.license = if let Some(xs) = x.as_array() {
            xs.iter()
                .map(|v| v.as_str().context("expected string licenses"))
                .collect::<Result<Vec<_>>>()?
                .join("\n")
        } else {
            x.as_str().context("expected license text")?.into()
        };
    }
    m.parameters = options::merge(m.parameters, &b["parameters"])?;
    options::Options::parse(&m.parameters, &Value::Null)?;
    if let Some(msgs) = b.get("messages").filter(|v| !v.is_null()) {
        let messages = msgs.as_array().context("messages must be an array")?;
        for msg in messages {
            ensure!(
                matches!(msg["role"].as_str(), Some("system" | "user" | "assistant"))
                    && msg["content"].is_string(),
                "invalid message"
            );
        }
        m.messages.clone_from(messages);
    }
    if !m.template.is_empty() {
        gotmpl::Template::new("check").parse(&m.template)?;
    }
    ensure!(
        b["if_missing"].is_null() || b["if_missing"].is_boolean(),
        "if_missing must be a boolean"
    );
    if b["if_missing"] == true {
        s.put_checked(m, false).await?;
    } else {
        s.put(m).await?;
    }
    let v = json!({"status":"success"});
    if b["stream"] == false {
        Ok(json(v))
    } else {
        Ok(frames(false, Body::from(format!("{v}\n"))))
    }
}

async fn transfer(store: Store, name: String, path: &str, b: Value) -> Result<Response> {
    let push = path == "/api/push";
    let fetch = path == "/api/p2p/fetch";
    let stream = b["stream"] != false;
    let (tx, mut rx) = mpsc::channel::<Value>(32);
    let task = tokio::spawn(async move {
        if push {
            store.push(&name, tx).await
        } else if !fetch && !b["url"].is_null() {
            store
                .pull_url(&name, field(&b, "url")?, field(&b, "digest")?, tx)
                .await
        } else if fetch {
            store
                .network
                .fetch(&store, &name, &b["tickets"], b["replace"] == true, tx)
                .await
        } else {
            store
                .pull_with(
                    &name,
                    tx,
                    b["p2p"] != false,
                    &b["tickets"],
                    b["if_missing"] == true,
                )
                .await
        }
    });
    let first = rx.recv().await;
    if !stream || first.is_none() {
        let mut last = first;
        while let Some(next) = rx.recv().await {
            last = Some(next);
        }
        task.await??;
        return Ok(json(last.context("empty registry response")?));
    }
    let stream = async_stream::stream! {
        if let Some(v)=first{yield Ok::<_,std::convert::Infallible>(format!("{v}\n"));}
        while let Some(v)=rx.recv().await{yield Ok(format!("{v}\n"));}
        if let Err(e)=task.await.context("transfer interrupted").and_then(|r|r){
            let v=json!({"error":format!("{e:#}")});
            yield Ok(format!("{v}\n"));
        }
    };
    Ok(frames(false, Body::from_stream(stream)))
}
