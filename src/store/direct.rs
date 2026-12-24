//! Standalone pinned GGUF downloads. The client for these requests never
//! inherits registry authorization, even if a user supplies a same-host URL.
use super::{Layer, MAX_BLOB, Model, Origin, Source, Store, digest_hex, normalize};
use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::{Client, Method, Response, StatusCode, Url, header};
use serde_json::{Value, json};
use std::{net::IpAddr, time::Duration};
use tokio::{fs, sync::mpsc::Sender};

fn loopback(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn validate(url: &Url) -> Result<()> {
    ensure!(
        url.username().is_empty() && url.password().is_none() && url.fragment().is_none(),
        "GGUF URL cannot contain credentials or a fragment"
    );
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && loopback(url)),
        "GGUF download requires HTTPS or loopback HTTP"
    );
    Ok(())
}

fn parse(input: &str) -> Result<Url> {
    let url = Url::parse(input).map_err(|_| anyhow!("invalid GGUF URL"))?;
    validate(&url)?;
    Ok(url)
}

fn client(url: &Url) -> Result<Client> {
    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .referer(false)
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(120));
    if loopback(url) {
        builder = builder.no_proxy();
    }
    Ok(builder.build()?)
}

pub(super) async fn request(
    client: &Client,
    input: &str,
    method: Method,
    offset: u64,
    end: Option<u64>,
) -> Result<Response> {
    let mut url = parse(input)?;
    let home = url.origin();
    for _ in 0..=5 {
        let mut req = client
            .request(method.clone(), url.clone())
            .header(header::ACCEPT_ENCODING, "identity");
        if let Some(last) = end {
            req = req.header(header::RANGE, format!("bytes={offset}-{last}"));
        } else if offset > 0 {
            req = req.header(header::RANGE, format!("bytes={offset}-"));
        }
        let response = req.send().await.map_err(reqwest::Error::without_url)?;
        if !response.status().is_redirection() {
            return response
                .error_for_status()
                .map_err(|e| e.without_url().into());
        }
        let target = response
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .context("invalid GGUF redirect")?;
        let next = url
            .join(target)
            .map_err(|_| anyhow!("invalid GGUF redirect"))?;
        validate(&next)?;
        ensure!(
            next.scheme() == "https" || (url.scheme() == "http" && next.origin() == home),
            "refusing an insecure GGUF redirect"
        );
        url = next;
    }
    bail!("too many GGUF redirects")
}

fn checked_size(size: u64) -> Result<u64> {
    ensure!(
        (24..=MAX_BLOB).contains(&size),
        "invalid GGUF size (expected 24 bytes to 1 TiB)"
    );
    Ok(size)
}

fn content_length(response: &Response) -> Option<u64> {
    response
        .headers()
        .get(header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

async fn probe(c: &Client, url: &str) -> Result<u64> {
    // A presigned GET may explicitly disallow HEAD. Do not require a second
    // signature, or confuse a HEAD response's empty body with a zero-byte file.
    match request(c, url, Method::HEAD, 0, None).await {
        Ok(head)
            if head.status() == StatusCode::OK
                && !head.headers().contains_key(header::CONTENT_RANGE) =>
        {
            if let Some(size) = content_length(&head) {
                return checked_size(size);
            }
        }
        Err(err) if err.downcast_ref::<reqwest::Error>().is_none() => return Err(err),
        _ => {}
    }
    let r = request(c, url, Method::GET, 0, Some(0)).await?;
    let headers = r.headers();
    let size = match r.status() {
        StatusCode::OK if !headers.contains_key(header::CONTENT_RANGE) => content_length(&r),
        StatusCode::PARTIAL_CONTENT if content_length(&r).is_none_or(|n| n == 1) => {
            let mut ranges = headers.get_all(header::CONTENT_RANGE).iter();
            let value = ranges.next().and_then(|v| v.to_str().ok());
            ensure!(ranges.next().is_none(), "ambiguous GGUF probe range");
            value
                .and_then(|v| v.strip_prefix("bytes 0-0/"))
                .and_then(|v| v.parse().ok())
        }
        _ => None,
    };
    checked_size(size.context("server did not provide a valid GGUF length")?)
}

// Sanitize the whole error chain at the direct download boundary. Don't let
// transport-specific diagnostic context include a presigned request target.
fn public_error(error: anyhow::Error) -> anyhow::Error {
    match error.downcast_ref::<reqwest::Error>() {
        Some(e) => match e.status() {
            Some(status) => anyhow!("GGUF download failed with HTTP {status}"),
            None if e.is_timeout() => anyhow!("GGUF download timed out"),
            None => anyhow!("GGUF download request failed"),
        },
        None => error,
    }
}

impl Store {
    pub async fn pull_url(
        &self,
        name: &str,
        url: &str,
        digest: &str,
        tx: Sender<Value>,
    ) -> Result<()> {
        let name = normalize(name)?;
        let pin = digest.to_ascii_lowercase();
        let digest = format!("sha256:{}", pin.strip_prefix("sha256:").unwrap_or(&pin));
        digest_hex(&digest)?;
        let url = parse(url)?;
        self.check_destination(&name, false).await?;
        let _lock = self.transfer_lock(&digest)?;
        let c = client(&url).map_err(public_error)?;
        tx.send(json!({"status":"checking GGUF source","digest":digest}))
            .await?;
        let size = tokio::select! {
            _ = tx.closed() => bail!("download cancelled"),
            result = probe(&c,url.as_str()) => result.map_err(public_error)?,
        };
        let origin = Origin {
            source: Source::Direct(c),
            url: url.into(),
            size,
        };
        let layer = Layer {
            media_type: "application/octet-stream".into(),
            digest: digest.clone(),
            size,
        };
        self.download(&origin, &layer, &tx)
            .await
            .map_err(public_error)?;
        let path = self.path(&digest)?;
        for ext in ["swarm.part", "swarm.map", "swarm.hashes"] {
            let _ = fs::remove_file(path.with_extension(ext)).await;
        }
        tx.send(json!({"status":"writing manifest"})).await?;
        self.put_checked(
            Model {
                name,
                digest,
                size,
                ..Model::default()
            },
            false,
        )
        .await?;
        tx.send(json!({"status":"success"})).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
