//! Local, content-addressed GGUF storage and registry V2 transport.
//! A manifest is the commit point: no partially received file is reachable by name.
use std::{
    env,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use axum::body::Body;
use chrono::Utc;
use futures_util::{StreamExt, TryStreamExt, stream};
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode, Url, header};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use tokio::{
    fs::{self, File},
    io::{AsyncReadExt, AsyncWriteExt, BufWriter},
    sync::{Mutex, mpsc::Sender},
};
use tokio_util::io::ReaderStream;

const DEFAULT_REGISTRY: &str = "https://registry.ollama.ai";
const MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";
const CONFIG: &str = "application/vnd.docker.container.image.v1+json";
const MODEL: &str = "application/vnd.ollama.image.model";
const MAX_BLOB: u64 = 1 << 40;
const MAX_METADATA: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Model {
    pub name: String,
    pub digest: String,
    pub size: u64,
    pub modified_at: String,
    pub system: String,
    pub template: String,
    pub license: String,
    pub parameters: Value,
    pub messages: Vec<Value>,
    pub details: Value,
    pub model_info: Value,
}

#[derive(Clone)]
pub struct Store {
    root: PathBuf,
    pub(crate) writes: Arc<Mutex<()>>,
    pub network: crate::p2p::Network,
    registry: Registry,
}

pub fn normalize(name: &str) -> Result<String> {
    let name = name.to_ascii_lowercase();
    let name = name.strip_prefix("registry.ollama.ai/").unwrap_or(&name);
    ensure!(
        name.split('/').count() <= 2 && !name.starts_with("registry.ollama.ai/"),
        "invalid model namespace"
    );
    let name = name.strip_prefix("library/").unwrap_or(name);
    let (repo, tag) = name.split_once(':').unwrap_or((name, "latest"));
    let valid = |s: &str| {
        (1..=128).contains(&s.len())
            && s.as_bytes()[0].is_ascii_alphanumeric()
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    };
    ensure!(
        repo.split('/').all(valid) && valid(tag),
        "invalid model name: expected [namespace/]model[:tag]"
    );
    Ok(format!("{repo}:{tag}"))
}

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

fn digest_hex(value: &str) -> Result<&str> {
    let hex = value
        .strip_prefix("sha256:")
        .context("expected sha256: digest")?;
    ensure!(
        hex.len() == 64
            && hex
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
        "invalid sha256 digest"
    );
    Ok(hex)
}

impl Store {
    pub fn new(root: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(root.join("blobs"))?;
        std::fs::create_dir_all(root.join("manifests"))?;
        let registry = env::var("OLAMA_REGISTRY").ok();
        let token = registry
            .as_ref()
            .and_then(|_| env::var("OLAMA_REGISTRY_TOKEN").ok());
        Ok(Self {
            network: crate::p2p::Network::new(root.clone())?,
            root,
            writes: Arc::default(),
            registry: Registry::new(registry.as_deref(), token)?,
        })
    }

    pub fn path(&self, digest: &str) -> Result<PathBuf> {
        Ok(self
            .root
            .join("blobs")
            .join(format!("sha256-{}", digest_hex(digest)?)))
    }

    pub(crate) fn transfer_lock(&self, digest: &str) -> Result<std::fs::File> {
        let path = self.path(digest)?.with_extension("transfer.lock");
        let fd = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        fd.try_lock()
            .context("another transfer is active for this weight")?;
        Ok(fd)
    }

    // File names are fixed-length hashes, including on Windows where ':' is reserved.
    fn manifest(&self, name: &str) -> PathBuf {
        let key = hex::encode(Sha256::digest(name.as_bytes()));
        self.root.join("manifests").join(format!("{key}.json"))
    }

    pub async fn list(&self) -> Result<Vec<Model>> {
        let _guard = self.writes.lock().await;
        self.read_all().await
    }

    async fn read_all(&self) -> Result<Vec<Model>> {
        let mut entries = fs::read_dir(self.root.join("manifests")).await?;
        let mut models: Vec<Model> = vec![];
        while let Some(entry) = entries.next_entry().await? {
            if entry.path().extension().is_some_and(|ext| ext == "json") {
                models.push(serde_json::from_slice(&fs::read(entry.path()).await?)?);
            }
        }
        models.sort_by(|a, b| b.modified_at.cmp(&a.modified_at).then(a.name.cmp(&b.name)));
        Ok(models)
    }

    pub async fn get(&self, name: &str) -> Result<Model> {
        let name = normalize(name)?;
        let bytes = fs::read(self.manifest(&name)).await.map_err(|error| {
            let message = if error.kind() == std::io::ErrorKind::NotFound {
                format!("model '{name}' not found")
            } else {
                format!("cannot read model '{name}'")
            };
            anyhow::Error::new(error).context(message)
        })?;
        let model: Model = serde_json::from_slice(&bytes)?;
        ensure!(model.name == name, "model name does not match manifest");
        digest_hex(&model.digest)?;
        Ok(model)
    }

    pub async fn put(&self, model: Model) -> Result<()> {
        self.put_checked(model, true).await
    }

    pub(crate) async fn check_destination(&self, name: &str, replace: bool) -> Result<()> {
        ensure!(
            replace || !fs::try_exists(self.manifest(name)).await?,
            "model already exists; choose a new name or pass --replace to overwrite it"
        );
        Ok(())
    }

    pub(crate) async fn put_checked(&self, mut model: Model, replace: bool) -> Result<()> {
        model.name = normalize(&model.name)?;
        let path = self.path(&model.digest)?;
        let (details, info) = tokio::task::spawn_blocking(move || inspect(&path))
            .await?
            .context("invalid GGUF model")?;
        model.model_info = info;
        if !model.details.is_object() {
            model.details = json!({});
        }
        for (key, value) in details.as_object().unwrap() {
            if model.details[key].is_null() || model.details[key] == "" {
                model.details[key] = value.clone();
            }
        }
        if model.parameters.is_null() {
            model.parameters = json!({});
        }
        ensure!(model.parameters.is_object(), "parameters must be an object");
        let _guard = self.writes.lock().await;
        self.check_destination(&model.name, replace).await?;
        self.commit(model).await
    }

    async fn commit(&self, mut model: Model) -> Result<()> {
        model.size = fs::metadata(self.path(&model.digest)?).await?.len();
        model.modified_at = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        let old = match self.get(&model.name).await {
            Ok(existing) => Some(existing.digest),
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                None
            }
            Err(e) => return Err(e),
        };
        let tmp = NamedTempFile::new_in(self.root.join("manifests"))?;
        let mut file = File::from_std(tmp.reopen()?);
        file.write_all(&serde_json::to_vec(&model)?).await?;
        file.sync_all().await?;
        drop(file);
        if old.as_ref().is_some_and(|d| d != &model.digest) {
            self.network.unshare(&model.name).await?;
        }
        tmp.persist(self.manifest(&model.name))?;
        if let Some(old) = old
            && old != model.digest
        {
            self.prune(&old).await?;
        }
        Ok(())
    }

    pub async fn copy(&self, src: &str, dst: &str) -> Result<()> {
        let _guard = self.writes.lock().await;
        let mut model = self.get(src).await?;
        model.name = normalize(dst)?;
        self.commit(model).await
    }

    pub async fn remove(&self, name: &str) -> Result<()> {
        let _guard = self.writes.lock().await;
        let model = self.get(name).await?;
        self.network.unshare(&model.name).await?;
        fs::remove_file(self.manifest(&model.name)).await?;
        self.prune(&model.digest).await
    }

    async fn prune(&self, digest: &str) -> Result<()> {
        if !self.read_all().await?.iter().any(|m| m.digest == digest) {
            let result = fs::remove_file(self.path(digest)?).await;
            if let Err(e) = result
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(e.into());
            }
        }
        Ok(())
    }

    /// POST /api/blobs/:digest. Data stays invisible until the digest matches.
    pub async fn upload(&self, expected: &str, body: Body) -> Result<()> {
        let path = self.path(expected)?;
        let tmp = NamedTempFile::new_in(self.root.join("blobs"))?;
        let mut file = BufWriter::with_capacity(256 * 1024, File::from_std(tmp.reopen()?));
        let mut hasher = Sha256::new();
        let mut chunks = body.into_data_stream();
        let mut remaining = MAX_BLOB;
        while let Some(chunk) = chunks.try_next().await? {
            remaining = remaining
                .checked_sub(chunk.len() as u64)
                .context("blob exceeds 1 TiB")?;
            hasher.update(&chunk);
            file.write_all(&chunk).await?;
        }
        ensure!(
            format!("sha256:{:x}", hasher.finalize()) == expected,
            "digest mismatch"
        );
        file.flush().await?;
        file.get_ref().sync_all().await?;
        drop(file);
        let _guard = self.writes.lock().await;
        tmp.persist(path)?;
        Ok(())
    }
}

// Inspect untrusted files without invoking the inference engine. Bound every
// allocation and skip tokenizer arrays rather than copying them into manifests.
struct Gguf<R>(R);

impl<R: std::io::Read> Gguf<R> {
    fn bytes<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut out = [0; N];
        self.0.read_exact(&mut out)?;
        Ok(out)
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.bytes()?))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.bytes()?))
    }

    fn text(&mut self, max: u64) -> Result<String> {
        let n = self.u64()?;
        ensure!(n <= max, "oversized GGUF string");
        let mut buf = vec![0; n as usize];
        self.0.read_exact(&mut buf)?;
        Ok(String::from_utf8(buf)?)
    }

    fn skip(&mut self, len: u64) -> Result<()> {
        let mut bytes = std::io::Read::take(&mut self.0, len);
        ensure!(
            std::io::copy(&mut bytes, &mut std::io::sink())? == len,
            "truncated GGUF array"
        );
        Ok(())
    }

    fn value(&mut self, ty: u32) -> Result<Value> {
        Ok(match ty {
            0 => json!(self.bytes::<1>()?[0]),
            1 => json!(i8::from_le_bytes(self.bytes()?)),
            2 => json!(u16::from_le_bytes(self.bytes()?)),
            3 => json!(i16::from_le_bytes(self.bytes()?)),
            4 => json!(self.u32()?),
            5 => json!(i32::from_le_bytes(self.bytes()?)),
            6 => json!(f32::from_le_bytes(self.bytes()?)),
            7 => json!(self.bytes::<1>()?[0] != 0),
            8 => json!(self.text(1024 * 1024)?),
            9 => {
                let subtype = self.u32()?;
                let n = self.u64()?;
                ensure!(n <= 16_777_216, "oversized GGUF array");
                if subtype == 8 {
                    let mut small = [0; 1024];
                    for _ in 0..n {
                        let len = self.u64()?;
                        if len <= 1024 {
                            self.0.read_exact(&mut small[..len as usize])?;
                        } else {
                            self.skip(len)?;
                        }
                    }
                } else {
                    let size = match subtype {
                        0 | 1 | 7 => 1,
                        2 | 3 => 2,
                        4..=6 => 4,
                        10..=12 => 8,
                        _ => bail!("unsupported GGUF array type"),
                    };
                    self.skip(size * n)?;
                }
                Value::Null
            }
            10 => json!(self.u64()?),
            11 => json!(i64::from_le_bytes(self.bytes()?)),
            12 => json!(f64::from_le_bytes(self.bytes()?)),
            _ => bail!("unsupported GGUF value type"),
        })
    }
}

fn inspect(path: &Path) -> Result<(Value, Value)> {
    use std::io::{BufReader, Read};
    let file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    const LIMIT: u64 = 256 * 1024 * 1024;
    let mut input = Gguf(BufReader::new(file).take(LIMIT));
    ensure!(
        &input.bytes::<4>()? == b"GGUF" && matches!(input.u32()?, 2 | 3),
        "expected GGUF version 2 or 3"
    );
    let tensors = input.u64()?;
    let keys = input.u64()?;
    ensure!(
        (1..=1_000_000).contains(&tensors) && keys <= 65536,
        "invalid GGUF header counts"
    );
    let mut info = json!({});
    let mut budget = MAX_METADATA;
    let mut seen = std::collections::HashSet::new();
    for _ in 0..keys {
        let key = input.text(65535)?;
        ensure!(!key.is_empty() && !key.contains('\0'), "invalid GGUF key");
        ensure!(seen.insert(key.clone()), "duplicate GGUF key");
        let ty = input.u32()?;
        ensure!(
            key != "general.alignment" || ty == 4,
            "invalid GGUF alignment type"
        );
        let value = input.value(ty)?;
        let len = key.len() + value.as_str().map_or(16, str::len);
        budget = budget.checked_sub(len).context("excessive GGUF metadata")?;
        if !value.is_null() {
            info[key] = value;
        }
    }
    let alignment = info["general.alignment"].as_u64().unwrap_or(32);
    ensure!(
        alignment.is_power_of_two() && alignment <= 65536,
        "invalid GGUF alignment"
    );
    let mut params = 0_u64;
    let mut end = 0;
    for _ in 0..tensors {
        let name = input.text(65535)?;
        ensure!(
            !name.is_empty() && !name.contains('\0'),
            "invalid GGUF tensor name"
        );
        let dims = input.u32()?;
        ensure!((1..=4).contains(&dims), "invalid GGUF dimensions");
        let mut count = 1_u64;
        for _ in 0..dims {
            let dim = input.u64()?;
            ensure!(
                dim > 0 && dim <= size.saturating_mul(8),
                "invalid GGUF dimension"
            );
            count = count
                .checked_mul(dim)
                .context("GGUF tensor size overflow")?;
        }
        params = params
            .checked_add(count)
            .context("GGUF parameter count overflow")?;
        let dtype = input.u32()?;
        let offset = input.u64()?;
        ensure!(
            offset.is_multiple_of(alignment) && offset >= end,
            "invalid GGUF tensor offset"
        );
        // Lower bound for quantized formats; the engine validates exact block sizes.
        let min_bytes = match dtype {
            0 => count.saturating_mul(4),
            1 | 30 => count.saturating_mul(2),
            _ => count.div_ceil(8),
        };
        end = offset
            .checked_add(min_bytes)
            .context("GGUF tensor offset overflow")?;
    }
    let header_size = (LIMIT - input.0.limit()).next_multiple_of(alignment);
    ensure!(
        size >= header_size && size - header_size >= end,
        "truncated GGUF tensor data"
    );
    info["general.parameter_count"] = json!(params);
    let family = info["general.architecture"].as_str().unwrap_or_default();
    let quantization = if let Some(ty) = info["general.file_type"].as_u64() {
        // llama_ftype values, including the gaps for removed formats.
        const TYPES: &[&str] = &[
            "F32",
            "F16",
            "Q4_0",
            "Q4_1",
            "",
            "",
            "",
            "Q8_0",
            "Q5_0",
            "Q5_1",
            "Q2_K",
            "Q3_K_S",
            "Q3_K_M",
            "Q3_K_L",
            "Q4_K_S",
            "Q4_K_M",
            "Q5_K_S",
            "Q5_K_M",
            "Q6_K",
            "IQ2_XXS",
            "IQ2_XS",
            "Q2_K_S",
            "IQ3_XS",
            "IQ3_XXS",
            "IQ1_S",
            "IQ4_NL",
            "IQ3_S",
            "IQ3_M",
            "IQ2_S",
            "IQ2_M",
            "IQ4_XS",
            "IQ1_M",
            "BF16",
            "",
            "",
            "",
            "TQ1_0",
            "TQ2_0",
            "MXFP4_MOE",
            "NVFP4",
            "Q1_0",
            "Q2_0",
        ];
        TYPES.get(ty as usize).copied().unwrap_or_default()
    } else {
        ""
    };
    let param_size = info["general.size_label"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| match params {
            n if n >= 1_000_000_000 => format!("{:.2}B", n as f64 / 1e9),
            n if n >= 1_000_000 => format!("{:.2}M", n as f64 / 1e6),
            n => n.to_string(),
        });
    let details = json!({
        "format":"gguf","family":family, "families":if family.is_empty() { vec![] } else { vec![family] },
        "parameter_size":param_size,"quantization_level":quantization
    });
    Ok((details, info))
}

#[derive(Clone)]
struct Registry {
    client: Client,
    base: Url,
    token: Option<String>,
    allow_push: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Layer {
    media_type: String,
    digest: String,
    size: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Image {
    schema_version: u32,
    #[serde(default)]
    media_type: String,
    config: Layer,
    layers: Vec<Layer>,
}

impl Registry {
    fn new(base: Option<&str>, token: Option<String>) -> Result<Self> {
        let url = Url::parse(base.unwrap_or(DEFAULT_REGISTRY))?;
        ensure!(
            matches!(url.scheme(), "http" | "https")
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "OLAMA_REGISTRY must be an HTTP(S) base URL without credentials, query or fragment"
        );
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(120))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            client,
            base: url,
            token,
            allow_push: base.is_some(),
        })
    }

    fn repository(&self, name: &str) -> Result<(String, String)> {
        let name = normalize(name)?;
        let (repo, tag) = name.split_once(':').context("missing model tag")?;
        let namespace = if repo.contains('/') { "" } else { "library/" };
        Ok((
            format!(
                "{}/v2/{namespace}{repo}",
                self.base.as_str().trim_end_matches('/')
            ),
            tag.into(),
        ))
    }

    fn request(&self, method: Method, url: &Url) -> RequestBuilder {
        let req = self.client.request(method, url.clone());
        match &self.token {
            Some(token) if url.origin() == self.base.origin() => req.bearer_auth(token),
            _ => req,
        }
    }

    // Only reads can follow redirects, e.g. to the registry's object store.
    async fn get(&self, endpoint: &str, offset: u64) -> Result<Response> {
        self.get_range(endpoint, offset, None).await
    }

    async fn get_range(&self, endpoint: &str, offset: u64, end: Option<u64>) -> Result<Response> {
        let mut url = Url::parse(endpoint)?;
        for _ in 0..=5 {
            let mut req = self.request(Method::GET, &url);
            if let Some(last) = end {
                req = req
                    .header(header::RANGE, format!("bytes={offset}-{last}"))
                    .header(header::ACCEPT_ENCODING, "identity");
            } else if offset > 0 {
                req = req.header(header::RANGE, format!("bytes={offset}-"));
            }
            if endpoint.contains("/manifests/") {
                req = req.header(header::ACCEPT, MANIFEST);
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
                .context("redirect without Location")?;
            url = url.join(target.to_str()?)?;
            ensure!(
                url.scheme() == "https" || url.origin() == self.base.origin(),
                "insecure registry redirect"
            );
        }
        bail!("too many registry redirects")
    }

    async fn metadata(&self, url: &str, limit: usize) -> Result<Vec<u8>> {
        let mut response = self.get(url, 0).await?;
        let mut data = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url)?
        {
            ensure!(
                chunk.len() <= limit - data.len(),
                "registry metadata too large"
            );
            data.extend_from_slice(&chunk);
        }
        Ok(data)
    }

    async fn layer(&self, repo: &str, layer: Layer) -> Result<(String, Vec<u8>)> {
        let data = self
            .metadata(
                &format!("{repo}/blobs/{}", layer.digest),
                layer.size as usize,
            )
            .await?;
        ensure!(
            data.len() as u64 == layer.size && digest(&data) == layer.digest,
            "metadata checksum mismatch"
        );
        Ok((layer.media_type, data))
    }
}

pub(crate) struct Origin {
    registry: Registry,
    url: String,
    size: u64,
}
impl Origin {
    pub(crate) async fn range(&self, offset: u64, n: usize) -> Result<Vec<u8>> {
        let last = offset
            .checked_add(n as u64)
            .and_then(|x| x.checked_sub(1))
            .context("bad range")?;
        ensure!(last < self.size, "range past end");
        let mut r = self
            .registry
            .get_range(&self.url, offset, Some(last))
            .await?;
        ensure!(
            r.status() == StatusCode::PARTIAL_CONTENT,
            "registry does not support ranged reads"
        );
        let expected = format!("bytes {offset}-{last}/{}", self.size);
        ensure!(
            r.headers()
                .get(header::CONTENT_RANGE)
                .is_some_and(|v| v == expected.as_str()),
            "registry returned the wrong range"
        );
        let mut buf = Vec::with_capacity(n);
        while let Some(chunk) = r.chunk().await.map_err(reqwest::Error::without_url)? {
            ensure!(chunk.len() <= n - buf.len(), "registry range too large");
            buf.extend_from_slice(&chunk);
        }
        ensure!(buf.len() == n, "incomplete registry range");
        Ok(buf)
    }
}

fn progress(layer: &Layer, completed: u64) -> Value {
    json!({"status":format!("pulling {}",&layer.digest[7..19]),"digest":layer.digest,
           "total":layer.size,"completed":completed})
}

pub(crate) async fn hash_file(file: &mut File) -> Result<Sha256> {
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 1024 * 1024];
    loop {
        let n = file.read(&mut buffer).await?;
        if n == 0 {
            return Ok(hash);
        }
        hash.update(&buffer[..n]);
    }
}

impl Store {
    async fn download(&self, repo: &str, layer: &Layer, tx: &Sender<Value>) -> Result<()> {
        let path = self.path(&layer.digest)?;
        if let Ok(mut file) = File::open(&path).await
            && file.metadata().await?.len() == layer.size
            && format!("sha256:{:x}", hash_file(&mut file).await?.finalize()) == layer.digest
        {
            tx.send(progress(layer, layer.size)).await?;
            return Ok(());
        }
        let part = path.with_extension("partial");
        let raw = std::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(&part)?;
        raw.try_lock()
            .context("another download is already writing this layer")?;
        let mut file = File::from_std(raw);
        let mut done = file.metadata().await?.len();
        if done > layer.size {
            file.set_len(0).await?;
            done = 0;
        }
        let mut hash = hash_file(&mut file).await?;
        if done < layer.size {
            let mut response = self
                .registry
                .get(&format!("{repo}/blobs/{}", layer.digest), done)
                .await?;
            if response.status() == StatusCode::PARTIAL_CONTENT {
                let range = response
                    .headers()
                    .get(header::CONTENT_RANGE)
                    .context("missing Content-Range")?
                    .to_str()?;
                ensure!(
                    range.starts_with(&format!("bytes {done}-")),
                    "incorrect registry resume offset"
                );
            } else {
                ensure!(
                    response.status() == StatusCode::OK,
                    "unexpected registry response"
                );
                // A registry may ignore Range and return an entire blob.
                file.set_len(0).await?;
                done = 0;
                hash = Sha256::new();
            }
            tx.send(progress(layer, done)).await?;
            let mut last = done;
            let mut writer = BufWriter::with_capacity(1024 * 1024, &mut file);
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(reqwest::Error::without_url)?
            {
                ensure!(
                    chunk.len() as u64 <= layer.size - done,
                    "registry blob exceeds declared size"
                );
                hash.update(&chunk);
                writer.write_all(&chunk).await?;
                done += chunk.len() as u64;
                if done - last >= 4 * 1024 * 1024 {
                    tx.send(progress(layer, done)).await?;
                    last = done;
                }
            }
            writer.flush().await?;
        }
        ensure!(
            done == layer.size,
            "incomplete download, run pull again to resume"
        );
        tx.send(progress(layer, done)).await?;
        tx.send(json!({"status":"verifying sha256 digest"})).await?;
        if format!("sha256:{:x}", hash.finalize()) != layer.digest {
            file.set_len(0).await?;
            bail!("registry model checksum mismatch");
        }
        file.sync_all().await?;
        let _guard = self.writes.lock().await;
        fs::rename(part, path).await?;
        Ok(())
    }

    #[cfg(test)]
    pub async fn pull(&self, name: &str, progress: Sender<Value>) -> Result<()> {
        self.pull_with(name, progress, true, &Value::Null).await
    }
    pub async fn pull_with(
        &self,
        name: &str,
        progress: Sender<Value>,
        p2p: bool,
        tickets: &Value,
    ) -> Result<()> {
        let (repo, tag) = self.registry.repository(name)?;
        progress.send(json!({"status":"pulling manifest"})).await?;
        let bytes = self
            .registry
            .metadata(&format!("{repo}/manifests/{tag}"), 1024 * 1024)
            .await?;
        let image: Image = serde_json::from_slice(&bytes)?;
        ensure!(
            image.schema_version == 2 && image.layers.len() <= 64,
            "unsupported registry manifest"
        );
        let mut weights = None;
        let mut extra = vec![];
        let mut remaining = MAX_METADATA as u64;
        for layer in image.layers.into_iter().chain([image.config]) {
            digest_hex(&layer.digest)?;
            if layer.media_type == MODEL {
                ensure!(
                    (24..=MAX_BLOB).contains(&layer.size),
                    "invalid registry model size"
                );
                ensure!(
                    weights.is_none(),
                    "multiple weight layers are not supported"
                );
                weights = Some(layer);
            } else {
                ensure!(
                    layer.size <= remaining,
                    "oversize metadata or unsupported adapter/projector"
                );
                remaining -= layer.size;
                extra.push(layer);
            }
        }
        let weights = weights.context("manifest contains no GGUF model")?;
        let mut model = Model {
            name: normalize(name)?,
            digest: weights.digest.clone(),
            ..Model::default()
        };
        let mut metadata = stream::iter(extra)
            .map(|layer| self.registry.layer(&repo, layer))
            .buffered(4);
        while let Some((ty, data)) = metadata.try_next().await? {
            match ty.as_str() {
                CONFIG | "application/vnd.oci.image.config.v1+json" => {
                    let config: Value = serde_json::from_slice(&data)?;
                    model.details = json!({
                        "format": config["model_format"], "family":config["model_family"],
                        "families": config["model_families"],"parameter_size":config["model_type"],
                        "quantization_level":config["file_type"]
                    });
                }
                "application/vnd.ollama.image.system" => model.system = String::from_utf8(data)?,
                "application/vnd.ollama.image.template" | "application/vnd.ollama.image.prompt" => {
                    model.template = String::from_utf8(data)?
                }
                "application/vnd.ollama.image.license" => {
                    if !model.license.is_empty() {
                        model.license.push('\n');
                    }
                    model.license.push_str(std::str::from_utf8(&data)?);
                }
                "application/vnd.ollama.image.params" => {
                    model.parameters = serde_json::from_slice(&data)?
                }
                "application/vnd.ollama.image.messages" => {
                    model.messages = serde_json::from_slice(&data)?
                }
                _ => bail!("unsupported registry layer: {ty}"),
            }
        }
        model.size = weights.size;
        let origin = Origin {
            registry: self.registry.clone(),
            url: format!("{repo}/blobs/{}", weights.digest),
            size: weights.size,
        };
        if !p2p
            || !self
                .network
                .hybrid(self, &model, origin, tickets, &progress)
                .await?
        {
            let _lock = self.transfer_lock(&weights.digest)?;
            self.download(&repo, &weights, &progress).await?;
            let path = self.path(&weights.digest)?;
            for ext in ["swarm.part", "swarm.map", "swarm.hashes"] {
                let _ = fs::remove_file(path.with_extension(ext)).await;
            }
        }
        progress.send(json!({"status":"writing manifest"})).await?;
        self.put(model).await?;
        progress.send(json!({"status":"success"})).await?;
        Ok(())
    }
}

impl Registry {
    async fn send_layer(&self, repo: &str, layer: &Layer, body: reqwest::Body) -> Result<()> {
        let url = Url::parse(&format!("{repo}/blobs/{}", layer.digest))?;
        let head = self.request(Method::HEAD, &url).send().await?;
        match head.status() {
            StatusCode::OK => return Ok(()),
            StatusCode::NOT_FOUND => {}
            code => bail!("registry blob check failed: {code}"),
        }
        let start = Url::parse(&format!("{repo}/blobs/uploads/"))?;
        let response = self
            .request(Method::POST, &start)
            .header(header::CONTENT_LENGTH, 0)
            .send()
            .await?;
        ensure!(
            response.status() == StatusCode::ACCEPTED,
            "registry rejected upload: {}",
            response.status()
        );
        let location = response
            .headers()
            .get(header::LOCATION)
            .context("missing upload Location")?;
        let mut target = start.join(location.to_str()?)?;
        ensure!(
            target.origin() == self.base.origin(),
            "cross-origin upload Location denied"
        );
        target
            .query_pairs_mut()
            .append_pair("digest", &layer.digest);
        let response = self
            .request(Method::PUT, &target)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::CONTENT_LENGTH, layer.size)
            .body(body)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        ensure!(
            response.status() == StatusCode::CREATED,
            "registry upload failed: {}",
            response.status()
        );
        Ok(())
    }

    async fn send_bytes(&self, repo: &str, media_type: &str, bytes: Vec<u8>) -> Result<Layer> {
        let layer = Layer {
            media_type: media_type.into(),
            digest: digest(&bytes),
            size: bytes.len() as u64,
        };
        self.send_layer(repo, &layer, bytes.into()).await?;
        Ok(layer)
    }
}

impl Store {
    /// Push only to a registry explicitly configured by the server operator.
    pub async fn push(&self, name: &str, progress: Sender<Value>) -> Result<()> {
        let registry = &self.registry;
        ensure!(
            registry.allow_push,
            "push disabled: configure OLAMA_REGISTRY on the server"
        );
        let (repo, tag) = registry.repository(name)?;
        let model = self.get(name).await?;
        let layer = Layer {
            media_type: MODEL.into(),
            digest: model.digest.clone(),
            size: model.size,
        };
        let file = File::open(self.path(&layer.digest)?).await?;
        progress
            .send(json!({"status":"pushing model","digest":layer.digest,"total":layer.size}))
            .await?;
        registry
            .send_layer(
                &repo,
                &layer,
                reqwest::Body::wrap_stream(ReaderStream::new(file)),
            )
            .await?;
        let mut layers = vec![layer];
        for (ty, bytes) in [
            ("system", model.system.into_bytes()),
            ("template", model.template.into_bytes()),
            ("license", model.license.into_bytes()),
            ("params", serde_json::to_vec(&model.parameters)?),
            (
                "messages",
                if model.messages.is_empty() {
                    vec![]
                } else {
                    serde_json::to_vec(&model.messages)?
                },
            ),
        ] {
            if !bytes.is_empty() {
                layers.push(
                    registry
                        .send_bytes(&repo, &format!("application/vnd.ollama.image.{ty}"), bytes)
                        .await?,
                );
            }
        }
        let details = model.details;
        let config = json!({
            "model_format":"gguf","model_family":details["family"],"model_families":details["families"],
            "model_type":details["parameter_size"],"file_type":details["quantization_level"],
            "architecture":"amd64","os":"linux",
            "rootfs":{"type":"layers","diff_ids":layers.iter().map(|l| &l.digest).collect::<Vec<_>>()}
        });
        let config = registry
            .send_bytes(&repo, CONFIG, serde_json::to_vec(&config)?)
            .await?;
        let image = Image {
            schema_version: 2,
            media_type: MANIFEST.into(),
            config,
            layers,
        };
        let target = Url::parse(&format!("{repo}/manifests/{tag}"))?;
        progress.send(json!({"status":"pushing manifest"})).await?;
        let response = registry
            .request(Method::PUT, &target)
            .header(header::CONTENT_TYPE, MANIFEST)
            .body(serde_json::to_vec(&image)?)
            .send()
            .await?;
        ensure!(
            response.status().is_success(),
            "registry manifest rejected: {}",
            response.status()
        );
        progress.send(json!({"status":"success"})).await?;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn test_gguf() -> Vec<u8> {
    fn add_text(bytes: &mut Vec<u8>, text: &str) {
        bytes.extend((text.len() as u64).to_le_bytes());
        bytes.extend(text.as_bytes());
    }
    let mut data = b"GGUF".to_vec();
    data.extend(3u32.to_le_bytes());
    data.extend(1u64.to_le_bytes());
    data.extend(3u64.to_le_bytes());
    add_text(&mut data, "general.architecture");
    data.extend(8u32.to_le_bytes());
    add_text(&mut data, "llama");
    add_text(&mut data, "general.file_type");
    data.extend(4u32.to_le_bytes());
    data.extend(0u32.to_le_bytes());
    add_text(&mut data, "llama.context_length");
    data.extend(4u32.to_le_bytes());
    data.extend(2048u32.to_le_bytes());
    add_text(&mut data, "test.weight");
    data.extend(1u32.to_le_bytes());
    data.extend(8u64.to_le_bytes());
    data.extend(0u32.to_le_bytes());
    data.extend(0u64.to_le_bytes());
    data.resize(data.len().next_multiple_of(32) + 32, 0);
    data
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use tokio::sync::mpsc;

    #[test]
    fn names_and_digests_cannot_escape_the_store() {
        assert_eq!(
            normalize("registry.ollama.ai/library/LLAMA3.2").unwrap(),
            "llama3.2:latest"
        );
        assert_eq!(
            normalize("my-user/M:v1_Q4_K_M").unwrap(),
            "my-user/m:v1_q4_k_m"
        );
        for bad in [
            "../x",
            "x/..",
            "x/:latest",
            "",
            "x:",
            "x:tag:tag",
            "a/b/c",
            "library/user/name",
            "registry.ollama.ai/registry.ollama.ai/foo",
            "a%2fb",
            "https://other/model",
            "x?b",
            "\\x",
        ] {
            assert!(normalize(bad).is_err(), "{bad}");
        }
        for bad in [
            "sha256:",
            "sha256:../../tmp",
            "bad",
            &format!("sha256:{}", "z".repeat(64)),
        ] {
            assert!(digest_hex(bad).is_err());
        }
    }

    #[test]
    fn registry_auth_is_bound_to_the_exact_origin() -> Result<()> {
        let registry = Registry::new(
            Some("https://registry.example"),
            Some("test-token".to_owned()),
        )?;
        for (url, authorized) in [
            ("https://registry.example/v2", true),
            ("https://registry.example:2443/redirect", false),
            ("https://cdn.example/upload", false),
            ("http://registry.example/downgrade", false),
        ] {
            let request = registry.request(Method::GET, &Url::parse(url)?).build()?;
            assert_eq!(
                request.headers().contains_key(header::AUTHORIZATION),
                authorized
            );
        }
        assert!(!Registry::new(None, None)?.allow_push);
        Ok(())
    }

    #[tokio::test]
    async fn failed_replace_keeps_original_and_success_prunes_stale_weights() -> Result<()> {
        let dir = tempdir()?;
        let store = Store::new(dir.path().into())?;
        let mut bytes = test_gguf();
        let original = digest(&bytes);
        store.upload(&original, Body::from(bytes.clone())).await?;
        let entry = |key: String| Model {
            name: "demo".into(),
            digest: key,
            ..Model::default()
        };
        store.put(entry(original.clone())).await?;
        let invalid = digest(b"invalid");
        store.upload(&invalid, Body::from("invalid")).await?;
        assert!(store.put(entry(invalid)).await.is_err());
        assert_eq!(store.get("demo").await?.digest, original);
        *bytes.last_mut().unwrap() = 1;
        let replacement = digest(&bytes);
        store.upload(&replacement, Body::from(bytes)).await?;
        store.put(entry(replacement.clone())).await?;
        assert_eq!(store.get("demo").await?.digest, replacement);
        assert!(!store.path(&original)?.exists());
        Ok(())
    }

    #[tokio::test]
    async fn upload_aliases_and_last_reference_cleanup() -> Result<()> {
        let temp = tempdir()?;
        let store = Store::new(temp.path().into())?;
        let bytes = test_gguf();
        let key = digest(&bytes);
        let path = store.path(&key)?;
        assert!(store.upload(&key, Body::from("wrong bytes")).await.is_err());
        assert!(!path.exists());
        store.upload(&key, Body::from(bytes.clone())).await?;
        store
            .put(Model {
                name: "Demo".into(),
                digest: key.clone(),
                ..Model::default()
            })
            .await?;
        store.copy("DEMO", "user/copy:v1").await?;
        let copy = store.get("user/copy:v1").await?;
        assert_eq!(copy.size, bytes.len() as u64);
        assert_eq!(copy.details["family"], "llama");
        assert_eq!(copy.details["quantization_level"], "F32");
        assert_eq!(copy.model_info["general.parameter_count"], 8);
        assert_eq!(copy.model_info["llama.context_length"], 2048);
        assert_eq!(store.list().await?.len(), 2);
        store.remove("demo:latest").await?;
        assert!(path.exists());
        store.remove(&copy.name).await?;
        assert!(!path.exists());
        assert!(store.list().await?.is_empty());
        Ok(())
    }

    #[test]
    fn invalid_or_truncated_gguf_is_rejected() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("model.gguf");
        let data = test_gguf();
        for n in [0, 4, 23, 24, 60, data.len() - 1] {
            std::fs::write(&path, &data[..n])?;
            assert!(inspect(&path).is_err());
        }
        let mut corrupt = data;
        corrupt[24..32].copy_from_slice(&u64::MAX.to_le_bytes());
        std::fs::write(&path, &corrupt)?;
        assert!(inspect(&path).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn private_registry_roundtrip_supports_resuming() -> Result<()> {
        use axum::{
            Router,
            body::Bytes,
            extract::{Path, Query},
            http::HeaderMap,
            response::IntoResponse,
            routing::{get, post, put},
        };
        use std::collections::HashMap;
        let blobs = Arc::new(Mutex::new(HashMap::<String, Bytes>::new()));
        let saved = blobs.clone();
        let image = Arc::new(Mutex::new(Bytes::new()));
        let loaded = image.clone();
        let router = Router::new()
            .route(
                "/v2/library/demo/blobs/uploads/",
                post(|| async {
                    (
                        StatusCode::ACCEPTED,
                        [(header::LOCATION, "/upload?state=x")],
                    )
                }),
            )
            .route(
                "/upload",
                put(
                    move |Query(q): Query<HashMap<String, String>>, body: Bytes| async move {
                        assert_eq!(q["state"], "x");
                        assert_eq!(q["digest"], digest(&body));
                        saved.lock().await.insert(q["digest"].clone(), body);
                        StatusCode::CREATED
                    },
                ),
            )
            .route(
                "/v2/library/demo/manifests/latest",
                put(move |bytes: Bytes| async move {
                    *image.lock().await = bytes;
                    StatusCode::CREATED
                })
                .get(move || async move { loaded.lock().await.clone() }),
            )
            .route(
                "/v2/library/demo/blobs/{digest}",
                get(move |Path(key): Path<String>, headers: HeaderMap| {
                    let files = blobs.clone();
                    async move {
                        let Some(body) = files.lock().await.get(&key).cloned() else {
                            return StatusCode::NOT_FOUND.into_response();
                        };
                        if body.starts_with(b"GGUF") {
                            assert_eq!(headers.get(header::RANGE).unwrap(), "bytes=13-");
                            let range = format!("bytes 13-{}/{}", body.len() - 1, body.len());
                            return (
                                StatusCode::PARTIAL_CONTENT,
                                [(header::CONTENT_RANGE, range)],
                                body.slice(13..),
                            )
                                .into_response();
                        }
                        body.into_response()
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let temp = tempdir()?;
        let mut store = Store::new(temp.path().into())?;
        store.registry = Registry::new(Some(&url), None)?;
        let bytes = test_gguf();
        let key = digest(&bytes);
        store.upload(&key, Body::from(bytes.clone())).await?;
        store
            .put(Model {
                name: "demo".into(),
                digest: key.clone(),
                system: "你好".into(),
                parameters: json!({"temperature":0.3}),
                ..Model::default()
            })
            .await?;
        let (tx, mut rx) = mpsc::channel(32);
        store.push("demo", tx.clone()).await?;
        store.remove("demo").await?;
        fs::write(store.path(&key)?.with_extension("partial"), &bytes[..13]).await?;
        store.pull("demo", tx).await?;
        let model = store.get("demo").await?;
        assert_eq!(model.system, "你好");
        assert_eq!(model.parameters["temperature"], 0.3);
        assert_eq!(fs::read(store.path(&key)?).await?, bytes);
        let mut successes = 0;
        while let Some(msg) = rx.recv().await {
            if msg["status"] == "success" {
                successes += 1;
            }
        }
        assert_eq!(successes, 2);
        server.abort();
        Ok(())
    }
}
