//! Direct, in-process inference from a GGUF path. This path never constructs
//! a registry, HTTP client, HTTP listener, peer endpoint or model store.
use crate::{
    engine::{Engine, Event},
    store::{Model, hash_file, inspect},
};
use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use serde_json::json;
use sha2::Digest;
use std::{
    io::{self, IsTerminal, Read, Write},
    path::PathBuf,
};

#[derive(Args)]
pub struct Infer {
    /// Path to a trusted, single-file GGUF
    file: PathBuf,
    /// Prompt or embedding input. If omitted, read a pipe
    input: Vec<String>,
    /// Generate a normalized embedding instead of text
    #[arg(long, conflicts_with_all = ["raw", "system", "num_predict", "temperature"])]
    embed: bool,
    /// Use the exact prompt, without a chat template
    #[arg(long, conflicts_with = "system")]
    raw: bool,
    /// System instruction for chat models
    #[arg(long)]
    system: Option<String>,
    /// Maximum generated tokens (default 128)
    #[arg(long)]
    num_predict: Option<u32>,
    /// Temperature for text generation (default 0)
    #[arg(long)]
    temperature: Option<f32>,
    /// Verify a trusted SHA-256 before loading (hex, optionally prefixed by sha256:)
    #[arg(long)]
    sha256: Option<String>,
    /// Emit a single JSON record including inference metrics
    #[arg(long)]
    json: bool,
}

impl Infer {
    pub async fn run(self) -> Result<()> {
        crate::cpu::require_inference_cpu()?;
        let mut text = self.input.join(" ");
        if self.input.is_empty() && !io::stdin().is_terminal() {
            io::stdin()
                .take(8 * 1024 * 1024 + 1)
                .read_to_string(&mut text)?;
        }
        ensure!(
            !text.trim().is_empty(),
            "provide text as an argument or pipe it on stdin"
        );
        ensure!(text.len() <= 8 * 1024 * 1024, "input exceeds 8 MiB");
        let path = self.file.canonicalize().context("cannot open GGUF file")?;
        let meta = tokio::fs::metadata(&path).await?;
        ensure!(meta.is_file(), "expected a regular GGUF file");
        let mut digest = String::new();
        if let Some(pin) = self.sha256 {
            let pin = pin.strip_prefix("sha256:").unwrap_or(&pin);
            ensure!(
                pin.len() == 64 && pin.bytes().all(|b| b.is_ascii_hexdigit()),
                "expected 64 hexadecimal SHA-256 digits"
            );
            let mut input = tokio::fs::File::open(&path).await?;
            let actual = hex::encode(hash_file(&mut input).await?.finalize());
            ensure!(actual.eq_ignore_ascii_case(pin), "GGUF SHA-256 mismatch");
            digest = format!("sha256:{actual}");
        }
        let (details, model_info) = inspect(&path).context("invalid GGUF file")?;
        let model = Model {
            name: "direct".into(),
            digest,
            size: meta.len(),
            details,
            model_info,
            ..Model::default()
        };
        let body = if self.embed {
            json!({"input":text,"keep_alive":0})
        } else {
            let temperature = self.temperature.unwrap_or(0.0);
            let num_predict = self.num_predict.unwrap_or(128);
            ensure!(
                temperature.is_finite() && num_predict > 0,
                "invalid generation options"
            );
            json!({"prompt":text,"raw":self.raw,"system":self.system,"keep_alive":0,
                "options":{"temperature":temperature,"num_predict":num_predict}})
        };
        let engine = Engine::new()?;
        let mut out = engine.submit(model, path, body, self.embed)?;
        let mut result = String::new();
        while let Some(event) = out.recv().await {
            match event {
                Event::Error(message) => bail!("{message}"),
                Event::Text(part) if self.json => result.push_str(&part),
                Event::Text(part) => {
                    print!("{part}");
                    io::stdout().flush()?;
                }
                Event::Done(mut metrics) => {
                    if self.json {
                        if !self.embed {
                            metrics["response"] = result.into();
                        }
                        println!("{metrics}");
                    } else if self.embed {
                        println!("{}", metrics["embeddings"][0]);
                    } else {
                        println!();
                    }
                    return Ok(());
                }
            }
        }
        bail!("local inference interrupted")
    }
}
