//! Check a named model against its local manifest before activation.
//! A missing manifest is the only condition which permits an implicit pull.
use crate::store::{Store, hash_file};
use anyhow::{Context, Result, ensure};
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;
use sha2::Digest;
use std::io::ErrorKind;
use tokio::{fs::File, sync::Semaphore};

const LIMIT: usize = 2;
static SLOTS: Semaphore = Semaphore::const_new(LIMIT);

pub fn changed() -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({"error":"model changed during deployment; verify it again","code":"model_changed"})),
    )
        .into_response()
}

pub async fn verify(store: &Store, name: &str) -> Result<Response> {
    let model = match store.get(name).await {
        Ok(m) => m,
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == ErrorKind::NotFound) =>
        {
            return Ok((
                StatusCode::NOT_FOUND,
                Json(json!({"error":"model is not installed","code":"model_not_found"})),
            )
                .into_response());
        }
        Err(e) => return Err(e),
    };
    let Ok(_slot) = SLOTS.try_acquire() else {
        return Ok((
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "error":"verification busy; retry shortly", "code":"verification_busy"
            })),
        )
            .into_response());
    };
    let path = store.path(&model.digest)?;
    let mut file = File::open(&path)
        .await
        .context("installed model weight unavailable")?;
    let meta = file.metadata().await?;
    ensure!(
        meta.is_file() && meta.len() == model.size,
        "installed model size mismatch"
    );
    let digest = format!("sha256:{:x}", hash_file(&mut file).await?.finalize());
    ensure!(model.digest == digest, "installed model SHA-256 mismatch");
    // Do not serialize unrelated transfers behind a multi-gigabyte hash.
    let _guard = store.writes.lock().await;
    let current = store.get(&model.name).await?;
    let latest = tokio::fs::metadata(path).await?;
    if current.digest != digest
        || current.size != model.size
        || current.modified_at != model.modified_at
        || latest.len() != meta.len()
        || latest.modified().ok() != meta.modified().ok()
    {
        return Ok(changed());
    }
    Ok(
        Json(json!({"model":model.name,"digest":digest,"size":model.size,"verified":true}))
            .into_response(),
    )
}
