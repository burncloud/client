//! Deployment checks the daemon's actual files before asking it to load a model.
//! Only an explicit missing-manifest response permits an installation attempt.
use super::{
    LocalWeight, check, checked_record, download_request, ensure_model, is_digest, send_json, size,
    transfer, url,
};
use anyhow::{Context, Result, ensure};
use clap::Args;
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Args)]
#[command(
    after_help = "Existing models are verified and reused without downloading or changing settings.\nUse --peer - for private tickets on stdin, one per line. Use --peers-only to skip the registry.\nExamples:\n  burncloud deploy demo --file ./model.gguf --keep-alive 30m\n  burncloud deploy demo --peers-only --peer - < model.ticket\n  burncloud deploy demo --offline --verify-only --json"
)]
pub(super) struct Deploy {
    /// Name to use for the model
    model: String,
    /// Import a local GGUF without a registry. Reuse a name only for the same digest
    #[arg(short, long, value_name = "GGUF", conflicts_with_all = ["peer","peers_only","no_p2p"])]
    file: Option<PathBuf>,
    /// Download a GGUF from a pinned HTTPS URL without a registry
    #[arg(long="url",value_name="HTTPS_URL",requires="sha256",conflicts_with_all=["peer","no_p2p","offline","file"])]
    source_url: Option<String>,
    /// Required file SHA-256 for --url. Also checked on local reuse
    #[arg(long, value_name = "HEX", requires = "source_url")]
    sha256: Option<String>,
    /// Supply a trusted source for installation. Repeat or use - for stdin
    #[arg(long, value_name = "TICKET", conflicts_with_all = ["no_p2p", "offline"])]
    peer: Vec<String>,
    /// Install missing weights directly from tickets without registry settings
    #[arg(long, requires = "peer")]
    peers_only: bool,
    /// Download missing models from the registry alone
    #[arg(long, conflicts_with = "offline")]
    no_p2p: bool,
    /// Use an existing installation or --file. Never pull or contact peers
    #[arg(long)]
    offline: bool,
    /// Verify the installed file without loading it (also works on seeders)
    #[arg(long)]
    verify_only: bool,
    /// Keep loaded for a duration (30m), seconds (90), or indefinitely (-1). Defaults to 5m
    #[arg(long, visible_alias = "keepalive", allow_negative_numbers = true,
          value_parser = lifetime, conflicts_with = "verify_only")]
    keep_alive: Option<Value>,
    /// Write only the final machine-readable result to stdout
    #[arg(long)]
    json: bool,
}

fn lifetime(text: &str) -> Result<Value, String> {
    if text == "-1" {
        return Ok(json!(-1));
    }
    let (duration, encoded) = if let Ok(seconds) = text.parse::<u64>() {
        (Duration::from_secs(seconds), json!(seconds))
    } else {
        let duration = crate::time_compat::parse_duration(text)
            .map_err(|_| "use a duration such as 30m, a positive number of seconds, or -1")?;
        (duration, json!(text))
    };
    if duration.is_zero() || duration > Duration::from_secs(315_360_000) {
        return Err("expected a positive lifetime up to 10 years, or -1 for indefinite".into());
    }
    Ok(encoded)
}

struct Verified {
    digest: String,
    size: u64,
}

async fn verify(client: &Client, name: &str) -> Result<Option<Verified>> {
    let response = client
        .post(url("verify"))
        .json(&json!({"model":name}))
        .send()
        .await?;
    if response.status() == StatusCode::NOT_FOUND {
        let error: Value = response
            .json()
            .await
            .context("expected a verification error")?;
        if error["code"] == "model_not_found" {
            return Ok(None);
        }
        anyhow::bail!(
            "{}. Check that the daemon supports /api/verify and the local weights exist",
            error["error"]
                .as_str()
                .unwrap_or("verification unavailable")
        );
    }
    let record = checked_record(&check(response).await?.bytes().await?)?;
    ensure!(
        record["verified"] == true && record["model"] == name,
        "server did not confirm verification for {name}"
    );
    let digest = record["digest"]
        .as_str()
        .filter(|s| is_digest(s))
        .context("missing or invalid verified digest")?;
    let size = record["size"]
        .as_u64()
        .filter(|n| *n > 0)
        .context("missing verified file size")?;
    Ok(Some(Verified {
        digest: digest.to_owned(),
        size,
    }))
}

/// The original file descriptor is kept open during hashing and upload.
/// A matching local name may carry templates or user settings, so never
/// rewrite it. Import rechecks the destination under its writer lock.
async fn install_file(
    client: &Client,
    model: &str,
    path: &Path,
) -> Result<(Verified, &'static str)> {
    let mut weight = LocalWeight::open(path).await?;
    if let Some(existing) = verify(client, model).await? {
        ensure!(
            existing.digest == weight.digest,
            "{model} already refers to different weights. Choose another model name"
        );
        return Ok((existing, "local"));
    }
    use tokio::io::AsyncSeekExt;
    use tokio_util::io::ReaderStream;
    let digest = weight.digest;
    weight.file.rewind().await?;
    let stream = ReaderStream::with_capacity(weight.file, 256 * 1024);
    let response = send_json(
        client
            .post(url("import"))
            .query(&[("model", model), ("sha256", digest.as_str())])
            .header(reqwest::header::CONTENT_LENGTH, weight.len)
            .body(reqwest::Body::wrap_stream(stream)),
    )
    .await?;
    ensure!(
        response["status"] == "success"
            && response["digest"] == digest
            && response["model"] == model,
        "server did not confirm GGUF import"
    );
    let installed = verify(client, model)
        .await?
        .context("missing model after file import")?;
    ensure!(
        installed.digest == digest,
        "{model} changed during import. Check its digest before use"
    );
    Ok((installed, "file"))
}

/// A --file session stays local even for interactive /load and concurrent
/// changes. A disappearing model must never trigger an implicit registry pull.
pub(super) async fn prepare_input(
    client: &Client,
    name: &str,
    file: Option<&Path>,
    body: &mut Value,
) -> Result<Value> {
    let model = crate::store::normalize(name)?;
    let checked = if let Some(path) = file {
        install_file(client, &model, path).await?.0
    } else if body["expected_digest"].is_string() {
        verify(client, &model)
            .await?
            .context("model is not installed in this local session")?
    } else {
        return ensure_model(client, name).await;
    };
    let info = send_json(client.post(url("show")).json(&json!({"model":model}))).await?;
    body["expected_digest"] = json!(checked.digest);
    Ok(info)
}

async fn preload(client: &Client, name: &str, digest: &str, keep_alive: Value) -> Result<String> {
    let loaded = send_json(client.post(url("generate")).json(&json!({
        "model":name,"expected_digest":digest,"prompt":"","keep_alive":keep_alive,"stream":false
    })))
    .await
    .context("preload failed. For storage-only nodes use --verify-only")?;
    ensure!(
        loaded["model"] == name && loaded["done"] == true && loaded["done_reason"] == "load",
        "daemon did not confirm loading {name}"
    );
    // Require the named weight to be resident. An unrelated alias may share
    // the digest, and a concurrent request may already have evicted this job.
    let state = send_json(client.get(url("ps"))).await?;
    let active = state["models"]
        .as_array()
        .context("missing resident models")?
        .iter()
        .find(|entry| {
            entry["name"] == name && entry["digest"] == digest.trim_start_matches("sha256:")
        })
        .context(
            "verified model is no longer loaded. Check burncloud ps, keep-alive and model slots",
        )?;
    Ok(active["expires_at"]
        .as_str()
        .context("missing model expiry")?
        .to_owned())
}

impl Deploy {
    pub(super) async fn execute(self, client: &Client) -> Result<()> {
        let model = crate::store::normalize(&self.model)?;
        eprintln!("verifying {model}");
        let (verified, source) = if let Some(path) = self.file {
            install_file(client, &model, &path).await?
        } else if let Some(source) = self.source_url {
            let request =
                super::direct_request(&model, &source, &self.sha256.context("missing --sha256")?)?;
            let (local, origin) = match verify(client, &model).await? {
                Some(existing) => (existing, "local"),
                None => {
                    transfer(client, "pull", request.clone()).await?;
                    (
                        verify(client, &model)
                            .await?
                            .context("missing model after URL download")?,
                        "url",
                    )
                }
            };
            ensure!(
                request["digest"] == local.digest,
                "model does not match --sha256. Choose another model name"
            );
            (local, origin)
        } else {
            match verify(client, &model).await? {
                Some(file) => (file, "local"),
                None => {
                    ensure!(
                        !self.offline,
                        "{model} is not installed. Remove --offline to install it"
                    );
                    let mut request = download_request(&model, self.peer, self.no_p2p)?;
                    let action = if self.peers_only {
                        "p2p/fetch"
                    } else {
                        // Ensure a concurrent create cannot be overwritten by a
                        // registry transfer started after a missing-model check.
                        request["if_missing"] = json!(true);
                        "pull"
                    };
                    transfer(client, action, request).await?;
                    eprintln!("verifying installed {model}");
                    let file = verify(client, &model)
                        .await?
                        .context("no model manifest after installation")?;
                    (file, action)
                }
            }
        };
        let mut result = json!({"model":model,"digest":verified.digest,"size":verified.size,
            "source":source,"verified":true,"status":"verified"});
        if !self.verify_only {
            eprintln!("preloading {model}");
            let expiry = preload(
                client,
                &model,
                &verified.digest,
                self.keep_alive.unwrap_or_else(|| json!("5m")),
            )
            .await?;
            result["expires_at"] = json!(expiry);
            result["status"] = json!("ready");
        }
        if self.json {
            println!("{result}");
        } else {
            println!(
                "{}  {}  {}  {}",
                if self.verify_only {
                    "verified"
                } else {
                    "ready"
                },
                model,
                size(verified.size),
                verified.digest
            );
            if let Some(until) = result["expires_at"].as_str() {
                println!("loaded until {until}");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod lifetime_tests {
    use super::lifetime;
    use serde_json::json;

    #[test]
    fn cli_lifetime_preserves_seconds_and_duration_policy() {
        for (text, expected) in [
            ("-1", json!(-1)),
            ("90", json!(90)),
            ("1h30m", json!("1h30m")),
            ("1.5s", json!("1.5s")),
            ("3650d", json!("3650d")),
        ] {
            assert_eq!(lifetime(text).unwrap(), expected, "{text}");
        }
        for invalid in [
            "0",
            "0s",
            "-5s",
            "-2",
            "10y",
            "0.1ns",
            "18446744073709551615s 1s",
        ] {
            assert!(lifetime(invalid).is_err(), "{invalid}");
        }
    }
}
