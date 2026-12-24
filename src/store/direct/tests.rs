use super::parse;
use crate::store::{Registry, Store, digest, test_gguf};
use anyhow::Result;
use axum::{
    Router,
    body::Bytes,
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::any,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use tempfile::tempdir;
use tokio::{fs, sync::mpsc};

const SECRET: &str = "private-signature-canary";

#[test]
fn accepts_only_safe_gguf_locations() {
    for url in [
        "file:///etc/hosts",
        "http://example.invalid/file",
        "http://127.0.0.1.example.invalid/file",
        "https://user:pass@example.invalid/x",
        "https://user@example.invalid/file",
        "https://example.invalid/file#fragment",
    ] {
        assert!(parse(url).is_err());
    }
    for url in [
        "https://example.invalid/file?signature=example",
        "http://127.0.0.1:7890/file",
        "http://[::1]/file",
        "http://localhost/file",
    ] {
        assert!(parse(url).is_ok());
    }
}

#[tokio::test]
async fn registry_off_disables_name_pulls_and_pushes_and_default_has_no_token() -> Result<()> {
    let root = tempdir()?;
    let mut store = Store::new(root.path().into())?;
    store.registry = Registry::configured(Some("off"), None)?;
    assert!(store.registry.is_none());
    let (tx, _rx) = mpsc::channel(32);
    for failure in [
        store.pull("sample", tx.clone()).await,
        store.push("sample", tx).await,
    ] {
        assert!(
            failure
                .unwrap_err()
                .to_string()
                .contains("BURNCLOUD_REGISTRY=off")
        );
    }
    for base in [None, Some("https://registry.ollama.ai")] {
        let registry = Registry::new(base, Some("private".into()))?;
        assert!(registry.token.is_none());
        assert!(!registry.allow_push);
    }
    Ok(())
}

async fn serve(headers: HeaderMap, method: Method, uri: Uri, calls: Arc<AtomicUsize>) -> Response {
    calls.fetch_add(1, SeqCst);
    if headers.contains_key(header::AUTHORIZATION)
        || headers.contains_key(header::REFERER)
        || !uri.query().unwrap_or_default().contains(SECRET)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    match uri.path() {
        "/forbidden" => return StatusCode::FORBIDDEN.into_response(),
        "/redirect" | "/loop" | "/unsafe" => {
            let next = match uri.path() {
                "/redirect" => "/no-head",
                "/unsafe" => "http://user:password@127.0.0.1:9/file",
                _ => "/loop",
            };
            return (
                StatusCode::TEMPORARY_REDIRECT,
                [(header::LOCATION, format!("{next}?sig={SECRET}"))],
            )
                .into_response();
        }
        "/no-head" if method == Method::HEAD => {
            return StatusCode::METHOD_NOT_ALLOWED.into_response();
        }
        "/file" | "/no-head" => {}
        _ => return StatusCode::NOT_FOUND.into_response(),
    }
    let data = Bytes::from(test_gguf());
    let size = data.len();
    match headers.get(header::RANGE).map(|v| v.to_str().unwrap()) {
        Some("bytes=0-0") => (
            StatusCode::PARTIAL_CONTENT,
            [(header::CONTENT_RANGE, format!("bytes 0-0/{size}"))],
            data.slice(..1),
        )
            .into_response(),
        Some("bytes=13-") => (
            StatusCode::PARTIAL_CONTENT,
            [(
                header::CONTENT_RANGE,
                format!("bytes 13-{}/{size}", size - 1),
            )],
            data.slice(13..),
        )
            .into_response(),
        Some(_) => StatusCode::BAD_REQUEST.into_response(),
        None => data.into_response(),
    }
}

async fn source() -> Result<(String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>)> {
    let calls = Arc::new(AtomicUsize::new(0));
    let hits = calls.clone();
    let app = Router::new().route(
        "/{name}",
        any(move |headers: HeaderMap, method: Method, uri: Uri| {
            serve(headers, method, uri, hits.clone())
        }),
    );
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", socket.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    Ok((url, calls, server))
}

#[tokio::test]
async fn signed_gguf_download_resumes_without_registry_or_credentials() -> Result<()> {
    let (base, calls, server) = source().await?;
    for path in ["file", "redirect"] {
        let root = tempdir()?;
        let mut store = Store::new(root.path().into())?;
        store.registry = if path == "file" {
            None
        } else {
            // Even an explicitly authenticated same-origin registry must not
            // transfer its bearer token to a signed direct download.
            Some(Registry::new(Some(&base), Some("private".into()))?)
        };
        let data = test_gguf();
        let key = digest(&data);
        let blob = store.path(&key)?;
        fs::write(blob.with_extension("partial"), &data[..13]).await?;
        let (tx, mut rx) = mpsc::channel(32);
        let url = format!("{base}/{path}?sig={SECRET}");
        store
            .pull_url("sample", &url, &key[7..].to_uppercase(), tx)
            .await?;
        let mut installed = false;
        while let Some(event) = rx.recv().await {
            assert!(!event.to_string().contains(SECRET));
            installed = event["status"] == "success";
        }
        assert!(installed);
        assert_eq!(fs::read(&blob).await?, data);
        let model = store.get("sample").await?;
        assert_eq!(model.digest, key);
        assert!(!serde_json::to_string(&model)?.contains(SECRET));
        let before = calls.load(SeqCst);
        let (tx, _rx) = mpsc::channel(32);
        assert!(store.pull_url("sample", &url, &key, tx).await.is_err());
        assert_eq!(calls.load(SeqCst), before);
    }
    server.abort();
    Ok(())
}

#[tokio::test]
async fn rejected_gguf_never_publishes_or_leaks_signed_targets() -> Result<()> {
    let (base, calls, server) = source().await?;
    let root = tempdir()?;
    let store = Store::new(root.path().into())?;
    let wrong = format!("sha256:{}", "0".repeat(64));
    for (path, pin, expected) in [
        ("file", "invalid", "invalid sha256"),
        ("file", &wrong, "checksum mismatch"),
        ("unsafe", &wrong, "credentials"),
        ("loop", &wrong, "too many"),
        ("forbidden", &wrong, "403"),
    ] {
        let (tx, _rx) = mpsc::channel(32);
        let url = format!("{base}/{path}?sig={SECRET}");
        let error = store.pull_url("sample", &url, pin, tx).await.unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains(expected), "{message}");
        assert!(!message.contains(SECRET) && !message.contains(&base));
        if pin == "invalid" {
            assert_eq!(calls.load(SeqCst), 0);
        }
        assert!(store.list().await?.is_empty());
        assert!(!store.path(&wrong)?.exists());
    }
    server.abort();
    Ok(())
}
