//! Capability-based, opt-in sharing of verified GGUF weights.
//! A ticket pins both the final SHA-256 and the fixed-size piece hash table.
//! Model settings and conversations are never part of the peer protocol.
mod download;
mod stats;
use crate::{
    store::{Model, Store, normalize},
    transport::Node,
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use stats::{Limits, Stats};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom},
    sync::{Mutex, OnceCell, Semaphore},
};

pub const PIECE: u64 = 4 * 1024 * 1024;
const MAX_PEERS: usize = 32;
const MAX_REGISTERED: usize = 512;
const PREFIX: &str = "burncloud1_";
fn hash(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}
fn valid_hex(x: &str) -> bool {
    x.len() == 64
        && x.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}
fn raw(s: &str) -> Result<&str> {
    s.strip_prefix("sha256:")
        .filter(|x| valid_hex(x))
        .context("invalid SHA-256")
}
fn piece_len(size: u64, i: u32) -> Result<usize> {
    let start = u64::from(i) * PIECE;
    ensure!(start < size, "piece outside blob");
    Ok((size - start).min(PIECE) as usize)
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Content {
    digest: String,
    size: u64,
    index: String,
}
impl Content {
    fn check(&self) -> Result<()> {
        raw(&self.digest)?;
        raw(&self.index)?;
        ensure!((24..=1 << 40).contains(&self.size), "invalid weight size");
        Ok(())
    }
    fn pieces(&self) -> usize {
        self.size.div_ceil(PIECE) as usize
    }
    fn check_index(&self, data: &[u8]) -> Result<()> {
        ensure!(
            data.len() == 32 * self.pieces() && hash(data) == self.index,
            "piece table mismatch"
        );
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ticket {
    addr: iroh::EndpointAddr,
    cap: String,
    content: Content,
}
impl Ticket {
    fn id(&self) -> String {
        // A replacement link for the same seeder and digest updates its addresses and secret.
        hex::encode(&Sha256::digest(format!("{}:{}", self.addr.id, self.content.digest))[..12])
    }
    fn encode(&self) -> Result<String> {
        Ok(format!(
            "{PREFIX}{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(self)?)
        ))
    }
    fn validate(&self) -> Result<()> {
        self.content.check()?;
        ensure!(
            valid_hex(&self.cap) && !self.addr.addrs.is_empty() && self.addr.addrs.len() <= 32,
            "invalid peer ticket"
        );
        Ok(())
    }
    fn decode(link: &str) -> Result<Self> {
        ensure!(link.len() <= 8192, "peer ticket too long");
        let data = URL_SAFE_NO_PAD
            .decode(
                link.trim()
                    .strip_prefix(PREFIX)
                    .or_else(|| link.trim().strip_prefix("olama1_"))
                    .context("invalid peer ticket prefix")?,
            )
            .map_err(|_| anyhow::anyhow!("invalid peer ticket encoding"))?;
        let t: Self = serde_json::from_slice(&data)
            .map_err(|_| anyhow::anyhow!("invalid peer ticket data"))?;
        t.validate()?;
        Ok(t)
    }
}
fn tickets(v: &Value) -> Result<Vec<Ticket>> {
    if v.is_null() {
        return Ok(Vec::new());
    }
    let list = v.as_array().context("tickets must be an array")?;
    ensure!(list.len() <= MAX_PEERS, "at most 32 tickets per request");
    list.iter()
        .map(|x| Ticket::decode(x.as_str().context("expected ticket string")?))
        .collect()
}

#[derive(Clone, Serialize, Deserialize)]
struct Grant {
    cap: String,
    content: Content,
    #[serde(skip)]
    sent: Arc<AtomicU64>,
}
#[derive(Default, Clone, Serialize, Deserialize)]
struct Config {
    shares: BTreeMap<String, Grant>,
    peers: BTreeMap<String, Ticket>,
}

struct Shared {
    root: PathBuf,
    config: RwLock<Config>,
    edit: Mutex<()>,
    enabled: bool,
    relay: bool,
    sources: Option<PathBuf>,
    parallelism: usize,
    stats: Stats,
    up: Limits,
    down: Limits,
    slots: Semaphore,
    indexing: Semaphore,
}
#[derive(Clone)]
pub struct Service(Arc<Shared>);

#[derive(Clone)]
pub struct Network {
    service: Service,
    node: Arc<OnceCell<Node>>,
}

fn number(key: &str, default: u64, min: u64, max: u64) -> Result<u64> {
    let Ok(v) = crate::config::var(key) else {
        return Ok(default);
    };
    let n = v.parse().with_context(|| format!("invalid {key}"))?;
    ensure!((min..=max).contains(&n), "{key} must be in {min}..={max}");
    Ok(n)
}

async fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path.parent().context("invalid state path")?;
    tokio::fs::create_dir_all(parent).await?;
    let tmp = tempfile::NamedTempFile::new_in(parent)?;
    let mut file = File::from_std(tmp.reopen()?);
    file.write_all(data).await?;
    file.sync_all().await?;
    drop(file);
    tmp.persist(path)?;
    #[cfg(unix)]
    File::open(parent).await?.sync_all().await?;
    Ok(())
}

impl Shared {
    fn blob(&self, c: &Content) -> Result<PathBuf> {
        Ok(self
            .root
            .join("blobs")
            .join(format!("sha256-{}", raw(&c.digest)?)))
    }
    fn index(&self, c: &Content) -> Result<PathBuf> {
        Ok(self
            .root
            .join("p2p")
            .join(format!("{}.hashes", raw(&c.index)?)))
    }
    fn config(&self) -> Config {
        self.config.read().unwrap().clone()
    }
    // An administrator can mount a read-only, atomically updated fleet list.
    // It is consulted only on pulls. It never exports a local grant.
    async fn catalog(&self) -> Result<Vec<Ticket>> {
        let Some(path) = &self.sources else {
            return Ok(Vec::new());
        };
        const LIMIT: u64 = 8193 * MAX_REGISTERED as u64;
        let meta = tokio::fs::metadata(path).await?;
        ensure!(meta.is_file() && meta.len() <= LIMIT, "invalid source file");
        let mut input = String::new();
        File::open(path)
            .await?
            .take(LIMIT + 1)
            .read_to_string(&mut input)
            .await?;
        ensure!(input.len() as u64 <= LIMIT, "source file too large");
        let mut contacts = Vec::new();
        for line in input
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with('#'))
        {
            ensure!(contacts.len() < MAX_REGISTERED, "too many sources");
            contacts.push(Ticket::decode(line)?);
        }
        Ok(contacts)
    }
    fn require(&self) -> Result<()> {
        ensure!(self.enabled, "P2P is disabled by BURNCLOUD_P2P");
        Ok(())
    }
    async fn edit<F>(&self, change: F) -> Result<()>
    where
        F: FnOnce(&mut Config) -> Result<()>,
    {
        let _guard = self.edit.lock().await;
        let mut cfg = self.config();
        change(&mut cfg)?;
        ensure!(
            cfg.peers.len() <= MAX_REGISTERED,
            "too many registered peers"
        );
        ensure!(cfg.shares.len() <= MAX_REGISTERED, "too many active shares");
        atomic_write(
            &self.root.join("p2p/state.json"),
            &serde_json::to_vec(&cfg)?,
        )
        .await?;
        *self.config.write().unwrap() = cfg;
        Ok(())
    }
    fn grant(&self, cap: &str) -> Result<Grant> {
        self.config
            .read()
            .unwrap()
            .shares
            .values()
            .find(|g| g.cap == cap)
            .cloned()
            .context("share unavailable")
    }
}

impl Service {
    pub async fn serve(&self, cap: &str, piece: Option<u32>) -> Result<Vec<u8>> {
        let s = &self.0;
        let grant = s.grant(cap)?;
        let c = &grant.content;
        let path = s.blob(c)?;
        let mut file = File::open(path).await?;
        ensure!(
            file.metadata().await?.len() == c.size,
            "shared weight changed"
        );
        let Some(i) = piece else {
            let mut buf = Vec::new();
            File::open(s.index(c)?)
                .await?
                .take(32 * c.pieces() as u64 + 1)
                .read_to_end(&mut buf)
                .await?;
            c.check_index(&buf)?;
            return Ok(buf);
        };
        let n = piece_len(c.size, i)?;
        let mut data = vec![0u8; n];
        file.seek(SeekFrom::Start(u64::from(i) * PIECE)).await?;
        file.read_exact(&mut data).await?;
        let mut index = File::open(s.index(c)?).await?;
        index.seek(SeekFrom::Start(u64::from(i) * 32)).await?;
        let mut expected = [0u8; 32];
        index.read_exact(&mut expected).await?;
        ensure!(
            Sha256::digest(&data)[..] == expected,
            "changed weight piece"
        );
        s.up.pace(n as u64).await;
        s.grant(cap)?; // revoke queued responses too
        grant.sent.fetch_add(n as u64, Ordering::Relaxed);
        s.stats.uploaded.fetch_add(n as u64, Ordering::Relaxed);
        Ok(data)
    }
}

impl Network {
    pub fn new(root: PathBuf) -> Result<Self> {
        let cfg = match std::fs::read(root.join("p2p/state.json")) {
            Ok(data) => serde_json::from_slice::<Config>(&data).context("invalid peer state")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => return Err(e.into()),
        };
        for (name, g) in &cfg.shares {
            ensure!(
                name == &normalize(name)? && valid_hex(&g.cap),
                "invalid share state"
            );
            g.content.check()?;
        }
        for t in cfg.peers.values() {
            t.validate()?;
        }
        let mode = crate::config::var("BURNCLOUD_P2P")
            .unwrap_or_else(|_| if cfg!(windows) { "off" } else { "direct" }.into());
        ensure!(
            matches!(mode.as_str(), "off" | "direct" | "relay"),
            "BURNCLOUD_P2P must be off, direct or relay"
        );
        ensure!(
            !cfg!(windows) || mode == "off",
            "Windows private P2P identity ACL and lifecycle are not yet verified; native Windows pilot is local-only"
        );
        let rate = |name| -> Result<Limits> {
            let n = number(name, 0, 0, 1 << 40)?;
            ensure!(
                n == 0 || n >= 16384,
                "{name} must be zero or at least 16384 bytes/s"
            );
            Ok(Limits::new(n))
        };
        let shared = Shared {
            root,
            config: RwLock::new(cfg),
            edit: Mutex::new(()),
            enabled: mode != "off",
            relay: mode == "relay",
            sources: crate::config::var_os("BURNCLOUD_P2P_SOURCES").map(Into::into),
            parallelism: number("BURNCLOUD_P2P_PARALLELISM", 6, 1, 16)? as usize,
            stats: Stats::default(),
            up: rate("BURNCLOUD_P2P_UPLOAD_BPS")?,
            down: rate("BURNCLOUD_P2P_DOWNLOAD_BPS")?,
            slots: Semaphore::new(4),
            indexing: Semaphore::new(1),
        };
        Ok(Self {
            service: Service(Arc::new(shared)),
            node: Arc::default(),
        })
    }
    async fn node(&self) -> Result<&Node> {
        let s = &self.service.0;
        s.require()?;
        self.node
            .get_or_try_init(|| async {
                let root = s.root.join("p2p");
                tokio::fs::create_dir_all(&root).await?;
                Node::bind(&root, s.relay, self.service.clone()).await
            })
            .await
    }
    pub async fn restore(&self) -> Result<()> {
        let s = &self.service.0;
        if s.enabled && !s.config.read().unwrap().shares.is_empty() {
            self.node().await?;
        }
        Ok(())
    }
    pub fn status(&self) -> Value {
        let s = &self.service.0;
        let cfg = s.config();
        let peers:Vec<_>=cfg.peers.iter().map(|(id,t)|json!({"id":id,"node_id":t.addr.id.to_string(),"digest":t.content.digest,"size":t.content.size})).collect();
        let shares:Vec<_>=cfg.shares.iter().map(|(m,g)|json!({"model":m,"digest":g.content.digest,"size":g.content.size,"uploaded":g.sent.load(Ordering::Relaxed)})).collect();
        let (active, last) = s.stats.snapshots();
        json!({"enabled":s.enabled,"relay":s.relay,"source_file":s.sources.is_some(),"node_id":self.node.get().map(|n|n.address().id.to_string()).unwrap_or_default(),
            "parallelism":s.parallelism,"upload_limit_bps":s.up.rate,"download_limit_bps":s.down.rate,
            "uploaded":s.stats.uploaded.load(Ordering::Relaxed),"downloaded":s.stats.downloaded.load(Ordering::Relaxed),
            "peers":peers,"shares":shares,"active":active,"last":last})
    }
    pub async fn add(&self, links: &Value) -> Result<()> {
        let list = tickets(links)?;
        ensure!(!list.is_empty(), "no peer tickets supplied");
        let s = &self.service.0;
        s.require()?;
        s.edit(|cfg| {
            for t in list {
                cfg.peers.insert(t.id(), t);
            }
            Ok(())
        })
        .await
    }
    pub async fn remove(&self, id: &str) -> Result<()> {
        self.service
            .0
            .edit(|cfg| {
                cfg.peers.remove(id).context("unknown peer")?;
                Ok(())
            })
            .await
    }
    pub async fn unshare(&self, name: &str) -> Result<()> {
        let name = normalize(name)?;
        if !self
            .service
            .0
            .config
            .read()
            .unwrap()
            .shares
            .contains_key(&name)
        {
            return Ok(());
        }
        self.service
            .0
            .edit(|cfg| {
                cfg.shares.remove(&name);
                Ok(())
            })
            .await
    }

    pub async fn share(&self, store: &Store, name: &str) -> Result<Value> {
        let s = &self.service.0;
        s.require()?;
        let _permit = s
            .indexing
            .try_acquire()
            .context("another model is being indexed")?;
        let m = store.get(name).await?;
        let node = self.node().await?;
        let mut file = File::open(store.path(&m.digest)?).await?;
        ensure!(
            file.metadata().await?.len() == m.size,
            "weight size mismatch"
        );
        let mut table = Vec::new();
        let mut hasher = Sha256::new();
        let mut buffer = vec![0; PIECE as usize];
        for i in 0..m.size.div_ceil(PIECE) {
            let n = piece_len(m.size, i as u32)?;
            file.read_exact(&mut buffer[..n]).await?;
            hasher.update(&buffer[..n]);
            table.extend_from_slice(&Sha256::digest(&buffer[..n]));
        }
        ensure!(
            format!("sha256:{:x}", hasher.finalize()) == m.digest,
            "cannot share corrupt weight"
        );
        let content = Content {
            digest: m.digest.clone(),
            size: m.size,
            index: hash(&table),
        };
        content.check()?;
        atomic_write(&s.index(&content)?, &table).await?;
        let mut key = [0u8; 32];
        getrandom::fill(&mut key)
            .map_err(|_| anyhow::anyhow!("could not create a private ticket"))?;
        let _guard = store.writes.lock().await;
        ensure!(
            store.get(&m.name).await?.digest == m.digest,
            "model changed during indexing"
        );
        let mut grant = Grant {
            content: content.clone(),
            cap: hex::encode(key),
            sent: Arc::default(),
        };
        s.edit(|cfg| {
            if let Some(old) = cfg.shares.get(&m.name).filter(|g| g.content == content) {
                grant = old.clone();
            }
            cfg.shares.insert(m.name.clone(), grant.clone());
            Ok(())
        })
        .await?;
        let t = Ticket {
            addr: node.address(),
            cap: grant.cap,
            content,
        };
        Ok(json!({"ticket":t.encode()?,"model":m.name,"digest":m.digest,"size":m.size}))
    }
}
