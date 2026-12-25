//! The client talks to the same API used by third-party applications.
//! Local GGUFs and Modelfiles are opened on the client, never by server path.
mod deploy;
use crate::modelfile;
use anyhow::{Context, Result, bail, ensure};
use clap::{Args, CommandFactory, Parser, Subcommand};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

#[derive(Parser)]
#[command(
    name = "burncloud",
    version,
    about = "BurnCloud Node — run and manage GGUF language models",
    after_help = "Examples:\n  burncloud serve\n  burncloud deploy local --file ./model.gguf --keep-alive 30m\n  burncloud run local 'Hello!'\n  burncloud create assistant -f ./Modelfile\n  burncloud show assistant --modelfile\n  burncloud p2p status"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Start the HTTP server
    Serve,
    /// Check this executable’s inference CPU requirements without opening a model or server
    CheckCpu,
    /// Observe local hardware and recommend pinned starter models without a server
    #[command(visible_alias = "recommend")]
    Hardware {
        #[arg(long)]
        json: bool,
    },
    /// Install, verify, preload and run a real smoke inference with a pinned starter
    QuickDeploy(deploy::QuickDeploy),
    /// Run or verify an explicitly authorized local, non-monetary sharing pilot
    #[command(subcommand)]
    Pilot(crate::pilot::PilotCommand),
    /// Run a local GGUF directly in this process. No server, store or network
    #[cfg(feature = "inference")]
    Infer(crate::direct::Infer),
    /// Create a model from a Modelfile
    Create {
        model: String,
        #[arg(short, long, default_value = "Modelfile")]
        file: PathBuf,
    },
    /// Show model information
    Show(Show),
    /// Run once, read a pipe, or start an interactive conversation
    Run(Run),
    /// Install if missing, verify the local weights and preload the model
    Deploy(deploy::Deploy),
    /// Create a text embedding
    Embed {
        model: String,
        /// Import a local GGUF without contacting the registry
        #[arg(short, long, value_name = "GGUF")]
        file: Option<PathBuf>,
        input: Vec<String>,
    },
    /// Unload a running model
    Stop { model: String },
    /// Download a model from a registry and peers, or a pinned HTTPS URL
    Pull {
        model: String,
        /// Download a GGUF directly without using a registry or replacing a model
        #[arg(long = "url", value_name = "HTTPS_URL", requires = "sha256", conflicts_with_all = ["peer","no_p2p"])]
        source_url: Option<String>,
        /// Expected file SHA-256 from a trusted source
        #[arg(long, value_name = "HEX", requires = "source_url")]
        sha256: Option<String>,
        /// Use a private ticket for this download. Repeat for more peers or use - for stdin
        #[arg(long, value_name = "TICKET", conflicts_with = "no_p2p")]
        peer: Vec<String>,
        /// Download from the registry alone
        #[arg(long)]
        no_p2p: bool,
    },
    /// Share and download GGUF weights with trusted peers
    #[command(name = "p2p", subcommand)]
    P2p(PeerCommand),
    /// Upload a model to the configured registry
    Push { model: String },
    /// List installed models
    #[command(visible_alias = "ls")]
    List {
        #[arg(long)]
        json: bool,
    },
    /// List loaded models
    Ps {
        #[arg(long)]
        json: bool,
    },
    /// Copy a model to a new name
    #[command(visible_alias = "copy")]
    Cp { source: String, destination: String },
    /// Remove one or more models
    #[command(visible_alias = "remove")]
    Rm {
        #[arg(required = true)]
        models: Vec<String>,
    },
    /// Show client and server versions
    Version,
}

#[derive(Subcommand)]
#[command(
    after_help = "Tickets grant access to weights. Only accept tickets from trusted sources.\nUse - to read tickets from stdin, one per line, keeping secrets out of shell history."
)]
enum PeerCommand {
    /// Show active transfers, saved peers, shares and traffic counters
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Share only this model's weights and print a private ticket on stdout
    Share { model: String },
    /// Revoke sharing for a model
    Unshare { model: String },
    /// Save one or more private tickets for future registry pulls
    Add {
        #[arg(required = true, value_name = "TICKET")]
        tickets: Vec<String>,
    },
    /// Forget a saved source by the ID shown in p2p status
    Remove { id: String },
    /// Download from peers without contacting the registry
    Fetch {
        /// Local name for the downloaded model
        model: String,
        /// Replace an existing model, including its local settings
        #[arg(long)]
        replace: bool,
        #[arg(required = true, value_name = "TICKET")]
        tickets: Vec<String>,
    },
}

#[derive(Args)]
#[group(multiple = false, id = "section")]
struct Sections {
    #[arg(long)]
    modelfile: bool,
    #[arg(long)]
    parameters: bool,
    #[arg(long)]
    template: bool,
    #[arg(long)]
    system: bool,
    #[arg(long)]
    license: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct Show {
    model: String,
    #[command(flatten)]
    sections: Sections,
}

#[derive(Args)]
struct Run {
    model: String,
    /// Import a local GGUF and keep the session independent of the registry
    #[arg(short, long, value_name = "GGUF")]
    file: Option<PathBuf>,
    prompt: Vec<String>,
    /// Output format, "json" or an inline JSON schema
    #[arg(long)]
    format: Option<String>,
    /// How long to retain the model after use (e.g. 5m, 0, -1)
    #[arg(long, allow_negative_numbers = true)]
    keepalive: Option<String>,
    /// Print token and timing statistics to stderr
    #[arg(long)]
    verbose: bool,
    /// Leave line wrapping to the terminal (default)
    #[arg(long)]
    nowordwrap: bool,
    /// Submit an unformatted prompt to /api/generate
    #[arg(long)]
    raw: bool,
    /// Maximum tokens per answer
    #[arg(long, allow_negative_numbers = true)]
    num_predict: Option<i64>,
    /// Override the model's system prompt
    #[arg(long, conflicts_with = "raw")]
    system: Option<String>,
}

pub async fn run() -> Result<()> {
    let Some(command) = Cli::parse().command else {
        Cli::command().print_help()?;
        return Ok(());
    };
    #[cfg(feature = "inference")]
    if let Command::Infer(args) = command {
        return args.run().await;
    }
    if matches!(command, Command::CheckCpu) {
        #[cfg(feature = "inference")]
        crate::cpu::require_inference_cpu()?;
        println!(
            "CPU preflight passed (inference={})",
            cfg!(feature = "inference")
        );
        return Ok(());
    }
    if let Command::Hardware { json } = command {
        let report = crate::hardware::snapshot(None).await;
        if json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            println!(
                "{} {} | logical CPUs: {} | observed available memory: {}",
                report.hardware.os,
                report.hardware.architecture,
                report
                    .hardware
                    .logical_cpus
                    .map_or_else(|| "unknown".into(), |n| n.to_string()),
                report
                    .hardware
                    .memory_available_bytes
                    .map_or_else(|| "unknown".into(), size)
            );
            println!("GPU observation: {}", report.hardware.gpu_observation);
            for gpu in &report.hardware.gpus {
                println!(
                    "  {}: {} | free {}/{} | CC {}",
                    gpu.index,
                    gpu.name,
                    size(gpu.free_bytes),
                    size(gpu.total_bytes),
                    gpu.compute_capability
                );
            }
            for p in &report.profiles {
                println!(
                    "{}  {}  {}  {:?}  {}",
                    p.profile.id,
                    p.profile.parameter_size,
                    p.profile.quantization,
                    p.compute,
                    p.reason
                );
            }
            println!(
                "{}; use a running server to select a backend.",
                report.scope
            );
        }
        return Ok(());
    }
    if let Command::Pilot(args) = command {
        return args.execute().await;
    }
    if matches!(command, Command::Serve) {
        return crate::serve().await;
    }
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()?;
    dispatch(&client, command).await.map_err(|err| {
        if err
            .downcast_ref::<reqwest::Error>()
            .is_some_and(reqwest::Error::is_connect)
        {
            err.context(format!(
                "cannot connect to {}. Start the service with `burncloud serve`",
                crate::base_url()
            ))
        } else {
            err
        }
    })
}

async fn dispatch(client: &Client, command: Command) -> Result<()> {
    // The compatible API may be occupied by a different product. Never send
    // local files, prompts or mutating operations before checking the daemon.
    let identity = client
        .get(url("runtime"))
        .timeout(Duration::from_secs(10))
        .send()
        .await?;
    ensure!(
        identity.status() == StatusCode::OK
            && identity
                .json::<Value>()
                .await
                .is_ok_and(|r| r["runtime"] == "burncloud-node"),
        "expected a BurnCloud Node server. Start burncloud serve on an unused BURNCLOUD_HOST"
    );
    match command {
        #[cfg(feature = "inference")]
        Command::Infer(_) => unreachable!(),
        Command::Serve | Command::CheckCpu | Command::Hardware { .. } | Command::Pilot(_) => {
            unreachable!()
        }
        Command::Create { model, file } => create(client, &model, &file).await?,
        Command::Run(args) => run_model(client, args).await?,
        Command::Deploy(args) => args.execute(client).await?,
        Command::QuickDeploy(args) => args.execute(client).await?,
        Command::Embed { model, file, input } => {
            let text = prompt(&input)?;
            ensure!(!text.is_empty(), "supply text as an argument or on stdin");
            let mut body = json!({"model":model});
            deploy::prepare_input(client, &model, file.as_deref(), &mut body).await?;
            embed(client, &body, &text).await?;
        }
        Command::Stop { model } => {
            let reply = send_json(client.post(url("generate")).json(&json!({
                "model": model, "prompt":"", "keep_alive": 0, "stream": false,
            })))
            .await?;
            ensure!(
                reply["done"] == true,
                "server did not finish unloading {model}"
            );
        }
        Command::Pull {
            model,
            peer,
            no_p2p,
            source_url,
            sha256,
        } => {
            let body = if let Some(source) = source_url {
                direct_request(&model, &source, &sha256.context("missing --sha256")?)?
            } else {
                download_request(&model, peer, no_p2p)?
            };
            transfer(client, "pull", body).await?;
        }
        Command::P2p(action) => peer_command(client, action).await?,
        Command::Push { model } => transfer(client, "push", json!({"model":model})).await?,
        Command::List { json } => list(client, false, json).await?,
        Command::Ps { json } => list(client, true, json).await?,
        Command::Cp {
            source,
            destination,
        } => {
            check(
                client
                    .post(url("copy"))
                    .json(&json!({
                        "source":source, "destination":destination
                    }))
                    .send()
                    .await?,
            )
            .await?;
            println!("copied '{source}' to '{destination}'");
        }
        Command::Rm { models } => {
            for model in models {
                check(
                    client
                        .delete(url("delete"))
                        .json(&json!({"model":model}))
                        .send()
                        .await?,
                )
                .await?;
                println!("deleted '{model}'");
            }
        }
        Command::Show(Show {
            model,
            sections: fields,
        }) => {
            let info = send_json(client.post(url("show")).json(&json!({"model": model}))).await?;
            let field = [
                (fields.modelfile, "modelfile"),
                (fields.system, "system"),
                (fields.template, "template"),
                (fields.license, "license"),
                (fields.parameters, "parameters"),
                (fields.json, "json"),
            ]
            .into_iter()
            .find_map(|(enabled, key)| enabled.then_some(key));
            show(&info, field.unwrap_or(""))?;
        }
        Command::Version => {
            println!("BurnCloud Node client {}", env!("CARGO_PKG_VERSION"));
            let server = send_json(client.get(url("version"))).await?;
            println!(
                "BurnCloud Node server {}",
                server["version"]
                    .as_str()
                    .context("missing server version")?
            );
        }
    }
    Ok(())
}

fn direct_request(model: &str, source: &str, sha256: &str) -> Result<Value> {
    let parsed = reqwest::Url::parse(source).context("expected a valid HTTPS URL")?;
    ensure!(
        parsed.scheme() == "https"
            && parsed.host_str().is_some()
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.fragment().is_none(),
        "use an HTTPS URL without a user name, password or fragment"
    );
    let value = sha256.strip_prefix("sha256:").unwrap_or(sha256);
    let digest = format!("sha256:{}", value.to_ascii_lowercase());
    ensure!(
        is_digest(&digest),
        "expected 64 hexadecimal digits in --sha256"
    );
    Ok(json!({"model":model, "url":source,"digest":digest,"if_missing":true}))
}

fn download_request(model: &str, peer: Vec<String>, no_p2p: bool) -> Result<Value> {
    let mut body = json!({"model":model});
    if no_p2p {
        body["p2p"] = json!(false);
    }
    if !peer.is_empty() {
        body["tickets"] = json!(read_tickets(peer, io::stdin().lock())?);
    }
    Ok(body)
}

fn read_tickets(source: Vec<String>, input: impl Read) -> Result<Vec<String>> {
    let mut tickets = Vec::new();
    let mut stdin = Some(input);
    for item in source {
        if item == "-" {
            let mut data = String::new();
            let mut limited = stdin
                .take()
                .context("stdin can be used only once")?
                .take(1_048_577);
            ensure!(
                limited.read_to_string(&mut data)? <= 1_048_576,
                "ticket input exceeds 1 MiB"
            );
            tickets.extend(
                data.lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_owned),
            );
        } else {
            ensure!(!item.trim().is_empty(), "empty ticket");
            tickets.push(item.trim().to_owned());
        }
    }
    ensure!(!tickets.is_empty(), "supply at least one trusted ticket");
    Ok(tickets)
}

fn counter(value: &Value, key: &str) -> u64 {
    value[key].as_u64().unwrap_or_default()
}

fn transfer_stats(v: &Value) -> String {
    format!(
        "{} peers · P2P {} · registry {} · reused {} · {}/s · {} retries",
        counter(v, "peers"),
        size(counter(v, "peer_bytes")),
        size(counter(v, "origin_bytes")),
        size(counter(v, "reused_bytes")),
        size(counter(v, "speed_bps")),
        counter(v, "retries")
    )
}

fn peer_status(state: &Value) {
    let limit = |key| match counter(state, key) {
        0 => "unlimited".to_string(),
        n => format!("{}/s", size(n)),
    };
    println!(
        "P2P {}    relay {}    parallelism {}",
        if state["enabled"] == true {
            "enabled"
        } else {
            "disabled"
        },
        if state["relay"] == true {
            "enabled"
        } else {
            "disabled"
        },
        counter(state, "parallelism")
    );
    if let Some(id) = state["node_id"].as_str().filter(|s| !s.is_empty()) {
        println!("Node {id}");
    }
    println!(
        "Uploaded {} ({})    downloaded {} ({})",
        size(counter(state, "uploaded")),
        limit("upload_limit_bps"),
        size(counter(state, "downloaded")),
        limit("download_limit_bps")
    );
    for (list, field, title) in [
        ("shares", "model", "Sharing"),
        ("peers", "id", "Saved peer"),
    ] {
        for item in state[list].as_array().into_iter().flatten() {
            let digest = item["digest"]
                .as_str()
                .unwrap_or("-")
                .trim_start_matches("sha256:");
            let extra = if list == "shares" {
                format!("uploaded {}", size(counter(item, "uploaded")))
            } else {
                format!("node {:.12}", item["node_id"].as_str().unwrap_or("-"))
            };
            println!(
                "{title} {}    {:.12}    {}    {extra}",
                item[field].as_str().unwrap_or("-"),
                digest,
                size(counter(item, "size"))
            );
        }
    }
    for (title, item) in state["active"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| ("Active", r))
        .chain(
            state
                .get("last")
                .filter(|r| r.is_object())
                .map(|r| ("Last", r)),
        )
    {
        println!(
            "{title} {}    {}    {} / {}    {}",
            item["model"].as_str().unwrap_or("-"),
            item["status"].as_str().unwrap_or("-"),
            size(counter(item, "completed")),
            size(counter(item, "total")),
            transfer_stats(item)
        );
        for source in item["sources"].as_array().into_iter().flatten() {
            println!(
                "  {:.12}    route samples: {}    {}",
                source["node_id"].as_str().unwrap_or("-"),
                source["route"].as_str().unwrap_or("-"),
                size(counter(source, "bytes"))
            );
        }
    }
}

async fn peer_command(client: &Client, action: PeerCommand) -> Result<()> {
    let (path, body) = match action {
        PeerCommand::Status { json } => {
            let state = send_json(client.get(url("p2p"))).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&state)?);
            } else {
                peer_status(&state);
            }
            return Ok(());
        }
        PeerCommand::Share { model } => {
            eprintln!("Verifying GGUF weights before sharing…");
            let reply =
                send_json(client.post(url("p2p/share")).json(&json!({"model":model}))).await?;
            let ticket = reply["ticket"]
                .as_str()
                .filter(|s| !s.is_empty())
                .context("missing share ticket")?;
            eprintln!(
                "Keep this ticket private. Anyone with it can download these weights while shared."
            );
            println!("{ticket}");
            return Ok(());
        }
        PeerCommand::Unshare { model } => ("p2p/unshare", json!({"model":model})),
        PeerCommand::Remove { id } => ("p2p/remove", json!({"id":id})),
        PeerCommand::Add { tickets } => (
            "p2p/add",
            json!({"tickets":read_tickets(tickets,io::stdin().lock())?}),
        ),
        PeerCommand::Fetch {
            model,
            tickets,
            replace,
        } => {
            let tickets = read_tickets(tickets, io::stdin().lock())?;
            return transfer(
                client,
                "p2p/fetch",
                json!({"model":model,"tickets":tickets,"replace":replace}),
            )
            .await;
        }
    };
    let reply = send_json(client.post(url(path)).json(&body)).await?;
    ensure!(
        reply["status"] == "success",
        "{path} did not confirm success"
    );
    println!("success");
    Ok(())
}

fn url(path: &str) -> String {
    format!("{}/api/{path}", crate::base_url().trim_end_matches('/'))
}

async fn check(response: Response) -> Result<Response> {
    let code = response.status();
    if code.is_success() {
        return Ok(response);
    }
    let text = response.text().await?;
    if let Ok(value) = serde_json::from_str::<Value>(&text)
        && let Some(err) = value["error"].as_str()
    {
        bail!("{code} — {err}");
    }
    bail!("{code} — {text}");
}

fn checked_record(bytes: &[u8]) -> Result<Value> {
    let value: Value = serde_json::from_slice(bytes).context("malformed API response")?;
    if let Some(error) = value["error"].as_str() {
        bail!("{error}");
    }
    Ok(value)
}

async fn send_json(request: RequestBuilder) -> Result<Value> {
    checked_record(&check(request.send().await?).await?.bytes().await?)
}

/// HTTP chunks may split JSON and even a single UTF-8 code point.
async fn records(mut response: Response, mut visit: impl FnMut(Value) -> Result<()>) -> Result<()> {
    let mut line = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        for part in chunk.split_inclusive(|x| *x == b'\n') {
            ensure!(
                line.len() + part.len() <= 16 * 1024 * 1024,
                "API record exceeds 16 MiB"
            );
            line.extend_from_slice(part);
            if line.last() == Some(&b'\n') {
                if !line.iter().all(u8::is_ascii_whitespace) {
                    visit(checked_record(&line)?)?;
                }
                line.clear();
            }
        }
    }
    if !line.iter().all(u8::is_ascii_whitespace) {
        visit(checked_record(&line)?)?;
    }
    Ok(())
}

async fn transfer(client: &Client, action: &str, mut body: Value) -> Result<()> {
    body["stream"] = json!(true);
    let response = check(client.post(url(action)).json(&body).send().await?).await?;
    let mut last = String::new();
    let interactive = io::stderr().is_terminal();
    let mut last_update_ms = 0;
    let mut complete = false;
    records(response, |record| {
        let status = record["status"]
            .as_str()
            .context("missing transfer status")?;
        complete = status == "success";
        let message = match (record["completed"].as_u64(), record["total"].as_u64()) {
            (Some(n), Some(total)) if total > 0 => {
                let pct = n.saturating_mul(100) / total;
                format!("{status} {pct:3}% of {}", size(total))
            }
            _ => status.to_string(),
        };
        let meter = if record["peer_bytes"].is_number() {
            format!(" · {}", transfer_stats(&record))
        } else {
            String::new()
        };
        // One percentage point can take minutes for a large model. Keep the
        // terminal responsive while retaining concise redirected output.
        let elapsed = counter(&record, "elapsed_ms");
        if message != last || (interactive && elapsed.saturating_sub(last_update_ms) >= 2_000) {
            eprintln!("{message}{meter}");
            last = message;
            last_update_ms = elapsed;
        }
        Ok(())
    })
    .await?;
    ensure!(complete, "{action} ended before success");
    Ok(())
}

async fn ensure_model(client: &Client, model: &str) -> Result<Value> {
    let show_request = || client.post(url("show")).json(&json!({"model":model}));
    let response = show_request().send().await?;
    if response.status() == StatusCode::NOT_FOUND {
        transfer(client, "pull", json!({"model":model,"if_missing":true})).await?;
        send_json(show_request()).await
    } else {
        checked_record(&check(response).await?.bytes().await?)
    }
}

struct LocalWeight {
    file: tokio::fs::File,
    digest: String,
    len: u64,
}

impl LocalWeight {
    async fn open(path: &Path) -> Result<Self> {
        let mut file = tokio::fs::File::open(path)
            .await
            .with_context(|| format!("cannot open {}", path.display()))?;
        let info = file.metadata().await?;
        ensure!(info.is_file(), "expected a GGUF file");
        let mut magic = [0u8; 4];
        file.read_exact(&mut magic).await?;
        ensure!(
            &magic == b"GGUF",
            "{} does not contain GGUF data",
            path.display()
        );
        let mut hash = Sha256::new();
        hash.update(magic);
        let mut buf = vec![0u8; 1024 * 1024];
        loop {
            let n = file.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
        }
        let digest = format!("sha256:{}", hex::encode(hash.finalize()));
        Ok(Self {
            file,
            digest,
            len: info.len(),
        })
    }

    async fn upload(mut self, client: &Client, path: &Path) -> Result<String> {
        let target = url(&format!("blobs/{}", self.digest));
        let head = client.head(&target).send().await?;
        if head.status() == StatusCode::NOT_FOUND {
            eprintln!("uploading {} ({})", path.display(), size(self.len));
            self.file.rewind().await?;
            let stream = ReaderStream::with_capacity(self.file, 256 * 1024);
            check(
                client
                    .post(target)
                    .header(reqwest::header::CONTENT_LENGTH, self.len)
                    .body(reqwest::Body::wrap_stream(stream))
                    .send()
                    .await?,
            )
            .await?;
        } else {
            check(head).await?;
        }
        Ok(self.digest)
    }
}

fn is_digest(name: &str) -> bool {
    name.strip_prefix("sha256:")
        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

async fn create(client: &Client, model: &str, file: &Path) -> Result<()> {
    let text = tokio::fs::read_to_string(file)
        .await
        .with_context(|| format!("cannot read {}", file.display()))?;
    let mut body = modelfile::parse(&text)?;
    body["model"] = json!(model);
    let source = body["from"].as_str().context("missing FROM")?;
    let src = Path::new(source);
    let local = src.is_absolute()
        || source.starts_with('.')
        || src
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("gguf"));
    let files = if is_digest(source) {
        Some(json!({"model.gguf": source}))
    } else if local {
        let path = file.parent().unwrap_or(Path::new(".")).join(src);
        let name = path
            .file_name()
            .and_then(|x| x.to_str())
            .context("invalid model filename")?;
        let digest = LocalWeight::open(&path)
            .await?
            .upload(client, &path)
            .await?;
        Some(json!({(name): digest}))
    } else {
        ensure_model(client, source).await?;
        None
    };
    if let Some(files) = files {
        body.as_object_mut()
            .context("invalid Modelfile")?
            .remove("from");
        body["files"] = files;
    }
    transfer(client, "create", body).await
}

fn size(bytes: u64) -> String {
    let mut n = bytes as f64;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if n < 1000.0 || unit == "TB" {
            return format!("{n:.1} {unit}");
        }
        n /= 1000.0;
    }
    unreachable!()
}

async fn list(client: &Client, loaded: bool, as_json: bool) -> Result<()> {
    let response = send_json(client.get(url(if loaded { "ps" } else { "tags" }))).await?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&response)?);
        return Ok(());
    }
    let models = response["models"]
        .as_array()
        .context("missing model list")?;
    let width = models
        .iter()
        .filter_map(|m| m["name"].as_str().map(str::len))
        .max()
        .unwrap_or(4)
        .max(4);
    let (label, field) = if loaded {
        ("UNTIL", "expires_at")
    } else {
        ("MODIFIED", "modified_at")
    };
    println!(
        "{:<width$}    {:12}    {:10}    {label}",
        "NAME", "ID", "SIZE"
    );
    for m in models {
        let name = m["name"].as_str().unwrap_or("-");
        let digest = m["digest"]
            .as_str()
            .unwrap_or("-")
            .trim_start_matches("sha256:");
        let bytes = size(m["size"].as_u64().unwrap_or_default());
        let timestamp = m[field].as_str().unwrap_or("-");
        println!("{name:<width$}    {digest:12.12}    {bytes:10}    {timestamp}");
    }
    Ok(())
}

fn show(info: &Value, field: &str) -> Result<()> {
    match field.trim_start_matches("--") {
        "" | "info" => {
            let details = &info["details"];
            println!("  Model");
            for (label, key) in [
                ("architecture", "family"),
                ("parameters", "parameter_size"),
                ("quantization", "quantization_level"),
                ("format", "format"),
            ] {
                if let Some(value) = details[key].as_str().filter(|v| !v.is_empty()) {
                    println!("    {label:16} {value}");
                }
            }
            if let Some(caps) = info["capabilities"].as_array() {
                println!("\n  Capabilities");
                for item in caps.iter().filter_map(Value::as_str) {
                    println!("    {item}");
                }
            }
            if let Some(parameters) = info["parameters"].as_str().filter(|v| !v.trim().is_empty()) {
                println!("\n  Parameters");
                for line in parameters.lines() {
                    println!("    {line}");
                }
            }
        }
        "json" => println!("{}", serde_json::to_string_pretty(info)?),
        key @ ("modelfile" | "system" | "template" | "license" | "parameters" | "messages") => {
            match &info[key] {
                Value::String(text) if text.ends_with('\n') => print!("{text}"),
                Value::String(text) => println!("{text}"),
                Value::Null => (),
                value => println!("{}", serde_json::to_string_pretty(value)?),
            }
        }
        _ => bail!("use /show [info|modelfile|system|template|license|parameters|messages|json]"),
    }
    Ok(())
}

fn prompt(words: &[String]) -> Result<String> {
    let mut text = String::new();
    if !io::stdin().is_terminal() {
        io::stdin().read_to_string(&mut text)?;
    }
    if !words.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&words.join(" "));
    }
    Ok(text)
}

fn format_value(input: &str) -> Result<Value> {
    if input == "json" {
        return Ok(json!("json"));
    }
    let schema: Value =
        serde_json::from_str(input).context("expected json or an inline JSON schema")?;
    ensure!(
        schema.is_object(),
        "format must be json or an inline JSON schema"
    );
    Ok(schema)
}

fn metric_line(v: &Value) {
    for key in [
        "total_duration",
        "load_duration",
        "prompt_eval_count",
        "prompt_eval_duration",
        "eval_count",
        "eval_duration",
    ] {
        if let Some(n) = v[key].as_u64() {
            if key.ends_with("duration") {
                eprintln!("{key:24} {:.3} ms", n as f64 / 1e6);
            } else {
                eprintln!("{key:24} {n}");
            }
        }
    }
    if let (Some(n), Some(t)) = (v["eval_count"].as_f64(), v["eval_duration"].as_f64())
        && t > 0.0
    {
        eprintln!("{:24} {:.2} tokens/s", "eval_rate", 1e9 * n / t);
    }
}

async fn embed(client: &Client, request: &Value, input: &str) -> Result<()> {
    let mut body = request.clone();
    body["input"] = json!(input);
    let result = send_json(client.post(url("embed")).json(&body)).await?;
    let first = result["embeddings"][0]
        .as_array()
        .context("no embedding returned")?;
    println!("{}", serde_json::to_string(first)?);
    Ok(())
}

async fn generate(client: &Client, route: &str, body: &Value, verbose: bool) -> Result<String> {
    let response = check(client.post(url(route)).json(body).send().await?).await?;
    let mut output = String::new();
    let mut complete = false;
    records(response, |part| {
        ensure!(!complete, "unexpected data after done");
        if let Some(thinking) = part["message"]["thinking"].as_str() {
            eprint!("{thinking}");
        }
        if let Some(text) = part["message"]["content"]
            .as_str()
            .or_else(|| part["response"].as_str())
        {
            print!("{text}");
            io::stdout().flush()?;
            output.push_str(text);
        }
        if part["done"] == true {
            complete = true;
            if verbose {
                metric_line(&part);
            }
        }
        Ok(())
    })
    .await?;
    ensure!(complete, "response ended before done");
    if !output.ends_with('\n') {
        println!();
    }
    Ok(output)
}

fn embedding_only(info: &Value) -> bool {
    info["capabilities"].as_array().is_some_and(|caps| {
        caps.iter().any(|s| s == "embedding") && !caps.iter().any(|s| s == "completion")
    })
}

/// Only completed turns are saved. A derived model inherits its template and
/// defaults from the source, but /api/create replaces the entire message list.
fn saved_session(
    name: &str,
    body: &Value,
    info: &Value,
    system: Option<&str>,
    turns: &[Value],
) -> Value {
    let mut history = info["messages"].as_array().cloned().unwrap_or_default();
    history.extend_from_slice(turns);
    let mut request = json!({
        "model":name, "from":body["model"], "parameters":body["options"],
        "messages":history,
    });
    if let Some(digest) = body["expected_digest"].as_str() {
        request["expected_digest"] = json!(digest);
    }
    if let Some(value) = system {
        request["system"] = json!(value);
    }
    request
}

async fn run_model(client: &Client, args: Run) -> Result<()> {
    let mut body = json!({"model":args.model, "options":{}});
    if let Some(duration) = args.keepalive {
        body["keep_alive"] = duration
            .parse::<i64>()
            .map_or_else(|_| json!(duration), |s| json!(s));
    }
    if let Some(limit) = args.num_predict {
        body["options"]["num_predict"] = json!(limit);
    }
    if let Some(format) = args.format {
        body["format"] = format_value(&format)?;
    }
    let interactive = args.prompt.is_empty() && io::stdin().is_terminal();
    ensure!(
        !interactive || !args.raw,
        "use --raw with a prompt or stdin"
    );
    let input = prompt(&args.prompt)?;
    let mut info =
        deploy::prepare_input(client, &args.model, args.file.as_deref(), &mut body).await?;
    if embedding_only(&info) && !interactive {
        return embed(client, &body, &input).await;
    }
    body["stream"] = json!(true);
    if args.raw || (!interactive && input.is_empty()) {
        body["prompt"] = json!(input);
        body["raw"] = json!(args.raw);
        generate(client, "generate", &body, args.verbose).await?;
        return Ok(());
    }
    let mut system = args.system;
    let mut turns = Vec::<Value>::new();
    let mut verbose = args.verbose;
    loop {
        let message = if interactive {
            let Some(line) = read_message()? else { break };
            if line.trim().is_empty() {
                continue;
            }
            if line.starts_with('/') {
                let (command, arg) = line.split_once(char::is_whitespace).unwrap_or((&line, ""));
                match command {
                    "/bye" | "/exit" | "/quit" => break,
                    "/clear" => {
                        turns.clear();
                        eprintln!("Cleared conversation history.");
                    }
                    "/load" if !arg.trim().is_empty() => {
                        let name = arg.trim();
                        match deploy::prepare_input(client, name, None, &mut body).await {
                            Ok(next) => {
                                info = next;
                                body["model"] = json!(name);
                                body["options"] = json!({});
                                if let Some(fields) = body.as_object_mut() {
                                    fields.remove("messages");
                                    fields.remove("format");
                                }
                                turns.clear();
                                system = None;
                                eprintln!("Loaded {name}.");
                            }
                            Err(err) => eprintln!("Error: {err:#}"),
                        }
                    }
                    "/save" if !arg.trim().is_empty() => {
                        let request =
                            saved_session(arg.trim(), &body, &info, system.as_deref(), &turns);
                        if let Err(err) = transfer(client, "create", request).await {
                            eprintln!("Error: {err:#}");
                        }
                    }
                    "/show" => {
                        if let Err(err) = show(&info, arg.trim()) {
                            eprintln!("{err}");
                        }
                    }
                    "/set" => {
                        if let Err(err) = setting(arg.trim(), &mut body, &mut system, &mut verbose)
                        {
                            eprintln!("{err}");
                        }
                    }
                    _ => eprintln!("{REPL_HELP}"),
                }
                continue;
            }
            line
        } else {
            input.clone()
        };
        if embedding_only(&info) {
            embed(client, &body, &message).await?;
            continue;
        }
        let mut messages = Vec::new();
        if let Some(text) = &system {
            messages.push(json!({"role":"system","content":text}));
        }
        messages.extend_from_slice(&turns);
        let user = json!({"role":"user", "content":message});
        messages.push(user.clone());
        body["messages"] = Value::Array(messages);
        match generate(client, "chat", &body, verbose).await {
            Ok(answer) => {
                turns.push(user);
                turns.push(json!({"role":"assistant", "content":answer}));
            }
            Err(err) if interactive => eprintln!("Error: {err:#}"),
            Err(err) => return Err(err),
        }
        if !interactive {
            break;
        }
    }
    Ok(())
}

const REPL_HELP: &str = r#"Available commands
  /clear                         Clear conversation history
  /save NAME                     Save the current chat as a derived model
  /load NAME                     Switch models and reset session overrides
  /show [info|system|template|parameters|modelfile|license|json]
  /set system TEXT               Set the system prompt
  /set parameter KEY VALUE       Override an inference option
  /set format json | /set noformat
  /set verbose | /set quiet
  /bye                           Exit
  Use triple quotes for multiline messages."#;

fn setting(
    arg: &str,
    body: &mut Value,
    system: &mut Option<String>,
    verbose: &mut bool,
) -> Result<()> {
    let (name, value) = arg.split_once(char::is_whitespace).unwrap_or((arg, ""));
    match name {
        "system" => *system = Some(value.trim_start().to_owned()),
        "verbose" => *verbose = true,
        "quiet" | "noverbose" => *verbose = false,
        "format" => body["format"] = format_value(value.trim())?,
        "noformat" => {
            body.as_object_mut()
                .context("invalid request")?
                .remove("format");
        }
        "parameter" => {
            let (key, val) = value
                .trim_start()
                .split_once(char::is_whitespace)
                .context("use /set parameter KEY VALUE")?;
            modelfile::set_parameter(&mut body["options"], key, val.trim_start())?;
        }
        _ => bail!("{REPL_HELP}"),
    }
    Ok(())
}

fn read_message() -> Result<Option<String>> {
    let mut message = String::new();
    loop {
        eprint!("{}", if message.is_empty() { ">>> " } else { "... " });
        io::stderr().flush()?;
        let mut line = String::new();
        if io::stdin().read_line(&mut line)? == 0 {
            return Ok(None);
        }
        if !message.is_empty() {
            message.push('\n');
        }
        message.push_str(line.trim_end_matches(['\r', '\n']));
        match message.strip_prefix("\"\"\"") {
            None => return Ok(Some(message)),
            Some(text) => {
                if let Some(done) = text.strip_suffix("\"\"\"") {
                    return Ok(Some(done.to_owned()));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_contract() {
        Cli::command().debug_assert();
        for line in [
            "burncloud deploy demo --file local.gguf --offline",
            "burncloud run local --file local.gguf hello",
            "burncloud embed vector -f embed.gguf hello",
            "burncloud deploy demo --keep-alive -1 --json",
            "burncloud deploy local --offline --verify-only",
            "burncloud deploy local --peers-only --peer -",
            "burncloud deploy demo --no-p2p --keepalive 90",
            "burncloud run demo --keepalive -1 --verbose hi there",
            "burncloud show bot --modelfile",
            "burncloud ls",
            "burncloud rm bot other",
            "burncloud create bot -f model.txt",
            "burncloud run demo --num-predict 8 --raw hello",
            "burncloud run bot hi --format json",
            "burncloud pull demo --peer first --peer second",
            "burncloud pull demo --no-p2p",
            "burncloud p2p status --json",
            "burncloud p2p share demo",
            "burncloud p2p unshare demo",
            "burncloud p2p add first second",
            "burncloud p2p remove source",
            "burncloud p2p fetch local-model -",
        ] {
            Cli::try_parse_from(line.split_whitespace()).unwrap();
        }
        for flags in [
            "--file local.gguf --peer -",
            "--peer - --offline",
            "--peer - --no-p2p",
            "--peers-only",
            "--verify-only --keep-alive 1h",
            "--keep-alive 0",
            "--keep-alive 0s",
            "--keep-alive -2",
            "--keep-alive typo",
        ] {
            let args = ["burncloud", "deploy", "demo"]
                .into_iter()
                .chain(flags.split_whitespace());
            assert!(Cli::try_parse_from(args).is_err(), "{flags}");
        }
        assert!(
            Cli::try_parse_from(["burncloud", "show", "demo", "--system", "--template"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["burncloud", "pull", "demo", "--no-p2p", "--peer", "-"]).is_err()
        );
        assert!(Cli::try_parse_from(["burncloud", "p2p", "fetch", "demo"]).is_err());
    }

    #[test]
    fn direct_download_requires_an_exclusive_source_and_a_digest() {
        let source = "https://weights.test/demo.gguf";
        let hash = "A".repeat(64);
        let input = [
            "burncloud",
            "pull",
            "demo",
            "--url",
            source,
            "--sha256",
            &hash,
        ];
        assert!(Cli::try_parse_from(input).is_ok());
        assert!(Cli::try_parse_from(&input[..5]).is_err());
        assert!(Cli::try_parse_from(input.into_iter().chain(["--peer", "-"])).is_err());
        assert!(Cli::try_parse_from(input.into_iter().chain(["--no-p2p"])).is_err());
        assert!(Cli::try_parse_from(["burncloud", "pull", "demo", "--sha256", &hash]).is_err());
        let body = direct_request("demo", source, &hash).unwrap();
        assert_eq!(
            body["digest"],
            format!("sha256:{}", hash.to_ascii_lowercase())
        );
        assert_eq!(body["if_missing"], true);
        assert_eq!(body["url"], source);
        assert!(direct_request("demo", source, "invalid").is_err());
        assert!(direct_request("demo", "http://weights.test/model.gguf", &hash).is_err());
        assert!(
            direct_request("demo", "https://user:secret@weights.test/model.gguf", &hash).is_err()
        );
    }

    #[test]
    fn private_ticket_stdin() {
        let args = vec!["one".into(), "-".into(), "four".into()];
        assert_eq!(
            read_tickets(args, "  two\r\n\nthree\n".as_bytes()).unwrap(),
            ["one", "two", "three", "four"]
        );
        assert!(read_tickets(vec!["-".into()], " ".as_bytes()).is_err());
        assert!(read_tickets(vec!["-".into(), "-".into()], "one".as_bytes()).is_err());
        assert!(read_tickets(vec!["-".into()], std::io::repeat(b'a')).is_err());
    }

    #[test]
    fn saving_a_derived_chat_keeps_history_in_order() {
        let request = saved_session(
            "copy",
            &json!({"model":"original","expected_digest":"pinned", "options":{"temperature":0.2}}),
            &json!({"messages":[{"role":"user","content":"saved"}]}),
            Some("new role"),
            &[json!({"role":"assistant","content":"reply"})],
        );
        assert_eq!(request["messages"][0]["content"], "saved");
        assert_eq!(request["messages"][1]["content"], "reply");
        assert_eq!(request["system"], "new role");
        assert_eq!(request["from"], "original");
        assert_eq!(request["expected_digest"], "pinned");
        assert_eq!(request["parameters"]["temperature"], 0.2);
    }

    #[test]
    fn repl_settings_preserve_types() {
        let mut body = json!({});
        let mut system = None;
        let mut verbose = false;
        for arg in [
            "system 你好 世界",
            "parameter num_ctx 4096",
            "format json",
            "verbose",
        ] {
            setting(arg, &mut body, &mut system, &mut verbose).unwrap();
        }
        assert_eq!(body, json!({"options":{"num_ctx":4096},"format":"json"}));
        assert_eq!(system.as_deref(), Some("你好 世界"));
        assert!(verbose);
        assert!(
            setting(
                "parameter temperature NaN",
                &mut body,
                &mut system,
                &mut verbose
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn accepts_fragmented_unicode_and_final_record_without_newline() {
        let fragments: Vec<_> = "{\"response\":\"茶\"}\r\n\n{\"done\":true}"
            .bytes()
            .map(|b| Ok::<_, io::Error>(vec![b]))
            .collect();
        let body = reqwest::Body::wrap_stream(futures_util::stream::iter(fragments));
        let response = axum::http::Response::new(body);
        let mut frames = Vec::new();
        records(response.into(), |v| {
            frames.push(v);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(frames, vec![json!({"response":"茶"}), json!({"done":true})]);
        assert!(checked_record(br#"{"error":"corrupt data"}"#).is_err());
        assert!(checked_record(b"{").is_err());
    }
}
