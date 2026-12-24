//! The final authority is the registry's digest for pull, or a trusted ticket
//! for an offline fetch. A bad piece is never marked present on disk.
use super::{
    Content, Model, Network, PIECE, Shared, Store, Ticket, piece_len, stats::Progress, tickets,
};
use crate::{
    store::{Origin, hash_file},
    transport::Peer,
};
use anyhow::{Context, Result, bail, ensure};
use futures_util::{
    StreamExt,
    stream::{self, FuturesUnordered},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    path::PathBuf,
    sync::atomic::Ordering,
    time::Duration,
};
use tokio::{
    fs::{self, File},
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom},
    sync::mpsc::Sender,
    time::{Instant, timeout, timeout_at},
};

enum Source {
    Seed { peer: Peer, cap: String, id: String },
    Registry(Origin),
}

impl Source {
    async fn read(&self, i: u32, n: usize) -> Result<Vec<u8>> {
        let data = match self {
            Self::Seed { peer, cap, .. } => peer.get(cap, Some(i)).await?,
            Self::Registry(origin) => {
                timeout(
                    Duration::from_secs(40),
                    origin.range(u64::from(i) * PIECE, n),
                )
                .await??
            }
        };
        ensure!(data.len() == n, "wrong piece length");
        Ok(data)
    }
}

struct Partial {
    data: File,
    part: PathBuf,
    map: File,
    map_path: PathBuf,
    final_path: PathBuf,
}
impl Partial {
    async fn open(path: PathBuf, c: &Content) -> Result<Self> {
        let part = path.with_extension("swarm.part");
        let map_path = path.with_extension("swarm.map");
        let open = |p: &PathBuf| -> Result<File> {
            let fd = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(p)?;
            Ok(File::from_std(fd))
        };
        let data = open(&part)?;
        let map = open(&map_path)?;
        if data.metadata().await?.len() != c.size {
            map.set_len(0).await?;
            data.set_len(c.size).await?;
        }
        map.set_len(c.pieces() as u64).await?;
        Ok(Self {
            data,
            part,
            map,
            map_path,
            final_path: path,
        })
    }
    async fn resume(
        &mut self,
        c: &Content,
        index: &[u8],
        p: &mut Progress,
        tx: &Sender<Value>,
    ) -> Result<VecDeque<u32>> {
        let mut bits = vec![0; c.pieces()];
        self.map.read_exact(&mut bits).await?;
        let mut needed = VecDeque::new();
        let mut buf = vec![0; PIECE as usize];
        // A previous registry-only pull may have left a contiguous prefix.
        // Borrow complete pieces only, and authenticate each against the
        // pinned index. Leave the original intact until final verification.
        let mut prefix = File::open(self.final_path.with_extension("partial"))
            .await
            .ok();
        let prefix_len = match &prefix {
            Some(f) => f.metadata().await?.len().min(c.size),
            None => 0,
        };
        for (i, &bit) in bits.iter().enumerate() {
            if bit == 1 {
                let n = piece_len(c.size, i as u32)?;
                self.data.seek(SeekFrom::Start(i as u64 * PIECE)).await?;
                self.data.read_exact(&mut buf[..n]).await?;
                if valid(index, i as u32, &buf[..n]) {
                    p.reused += n as u64;
                    if i % 16 == 0 {
                        tx.send(p.update("checking saved pieces")).await?;
                    }
                    continue;
                }
                self.map.seek(SeekFrom::Start(i as u64)).await?;
                self.map.write_all(&[0]).await?;
            }
            let offset = i as u64 * PIECE;
            let n = piece_len(c.size, i as u32)?;
            if offset + n as u64 <= prefix_len
                && let Some(f) = &mut prefix
            {
                f.seek(SeekFrom::Start(offset)).await?;
                f.read_exact(&mut buf[..n]).await?;
                if valid(index, i as u32, &buf[..n]) {
                    self.write(i as u32, &buf[..n]).await?;
                    p.reused += n as u64;
                    if i % 16 == 0 {
                        tx.send(p.update("checking saved pieces")).await?;
                    }
                    continue;
                }
            }
            needed.push_back(i as u32);
        }
        Ok(needed)
    }
    async fn write(&mut self, i: u32, data: &[u8]) -> Result<()> {
        self.data
            .seek(SeekFrom::Start(u64::from(i) * PIECE))
            .await?;
        self.data.write_all(data).await?;
        self.data.flush().await?;
        self.map.seek(SeekFrom::Start(i.into())).await?;
        self.map.write_all(&[1]).await?;
        // A restart rehashes every marked piece, including after a power loss.
        self.map.flush().await?;
        Ok(())
    }
    async fn commit(mut self, store: &Store, c: &Content) -> Result<()> {
        self.data.sync_all().await?;
        self.data.seek(SeekFrom::Start(0)).await?;
        let digest = format!("sha256:{:x}", hash_file(&mut self.data).await?.finalize());
        ensure!(digest == c.digest, "final model SHA-256 mismatch");
        let _guard = store.writes.lock().await;
        fs::rename(&self.part, &self.final_path).await?;
        drop(self.map);
        let _ = fs::remove_file(&self.map_path).await;
        let _ = fs::remove_file(self.final_path.with_extension("partial")).await;
        Ok(())
    }
}

async fn cached(path: &std::path::Path, c: &Content) -> Result<bool> {
    let Ok(mut file) = File::open(path).await else {
        return Ok(false);
    };
    if file.metadata().await?.len() != c.size
        || format!("sha256:{:x}", hash_file(&mut file).await?.finalize()) != c.digest
    {
        return Ok(false);
    }
    // run() holds the per-digest transfer lock. A local import can finish
    // while a previous network transfer is interrupted, leaving both formats.
    for ext in ["partial", "swarm.part", "swarm.map", "swarm.hashes"] {
        let _ = fs::remove_file(path.with_extension(ext)).await;
    }
    Ok(true)
}

fn valid(index: &[u8], i: u32, bytes: &[u8]) -> bool {
    let pos = i as usize * 32;
    index.get(pos..pos + 32) == Some(&Sha256::digest(bytes)[..])
}

struct PieceJob<'a> {
    shared: &'a Shared,
    sources: &'a [Source],
    content: &'a Content,
    index: &'a [u8],
    tx: &'a Sender<Value>,
}

impl PieceJob<'_> {
    async fn read(&self, src: usize, i: u32) -> (usize, u32, Result<Vec<u8>>) {
        let task = async {
            let n = piece_len(self.content.size, i)?;
            self.shared.down.pace(n as u64).await;
            let data = self.sources[src].read(i, n).await?;
            ensure!(valid(self.index, i, &data), "piece checksum mismatch");
            Ok(data)
        };
        (src, i, task.await)
    }

    async fn run(&self, partial: &mut Partial, p: &mut Progress) -> Result<()> {
        let mut tasks = partial.resume(self.content, self.index, p, self.tx).await?;
        let mut slots = VecDeque::from_iter(0..self.sources.len());
        let mut bad = HashSet::new();
        let mut inflight = FuturesUnordered::new();
        // Piece -> (original sender, deadline to try one independent sender,
        // outstanding attempts). A late copy never counts twice.
        let mut pending = BTreeMap::new();
        let mut proven = HashSet::new();
        // Start with a stream for each sender. Give remaining slots to peers
        // so the origin stays available for recovery without dominating the swarm.
        let parallel = self.shared.parallelism;
        let seeds = self
            .sources
            .iter()
            .filter(|s| matches!(s, Source::Seed { .. }))
            .count();
        if seeds > 0 {
            for i in self.sources.len()..parallel {
                slots.push_back((i - self.sources.len()) % seeds);
            }
        }
        self.tx
            .send(p.update("downloading verified pieces"))
            .await?;
        let mut last_error = None;
        loop {
            while inflight.len() < parallel && !tasks.is_empty() {
                let Some(src) = slots.pop_front() else { break };
                if bad.contains(&src) {
                    continue;
                }
                if let Some(i) = tasks.pop_front() {
                    pending.insert(i, (src, Some(Instant::now() + Duration::from_secs(3)), 1u8));
                    inflight.push(self.read(src, i));
                }
            }
            if pending.is_empty() {
                break;
            }
            // When an otherwise idle, proven sender is available at the tail,
            // race a slow piece. Do not bypass an intentional receiver cap.
            let hedge =
                if tasks.is_empty() && self.shared.down.rate == 0 && inflight.len() < parallel {
                    pending
                        .iter()
                        .filter_map(|(&i, &(source, deadline, _))| {
                            let when = deadline?;
                            let slot = slots.iter().position(|s| {
                                *s != source && !bad.contains(s) && proven.contains(s)
                            })?;
                            Some((when, i, slot))
                        })
                        .min()
                } else {
                    None
                };
            let next = if let Some((when, i, slot)) = hedge {
                match timeout_at(when, inflight.next()).await {
                    Ok(next) => next,
                    Err(_) => {
                        let other = slots.remove(slot).context("lost backup sender")?;
                        let task = pending.get_mut(&i).context("lost backup piece")?;
                        task.1 = None;
                        task.2 += 1;
                        p.hedges += 1;
                        inflight.push(self.read(other, i));
                        continue;
                    }
                }
            } else {
                inflight.next().await
            };
            let (src, i, result) = next.context("missing piece response")?;
            let Some(task) = pending.get_mut(&i) else {
                slots.push_back(src);
                continue;
            };
            task.2 -= 1;
            match result {
                Ok(data) => {
                    pending.remove(&i);
                    proven.insert(src);
                    partial.write(i, &data).await?;
                    let n = data.len() as u64;
                    match &self.sources[src] {
                        Source::Seed { peer, id, .. } => {
                            self.shared.stats.downloaded.fetch_add(n, Ordering::Relaxed);
                            let source = p.sources.entry(id.clone()).or_default();
                            source.0 = peer.route();
                            source.1 += n;
                        }
                        Source::Registry(_) => p.origin += n,
                    }
                    slots.push_back(src);
                    self.tx
                        .send(p.update("downloading verified pieces"))
                        .await?;
                }
                Err(e) => {
                    last_error = Some(e);
                    bad.insert(src);
                    if task.2 == 0 {
                        pending.remove(&i);
                        tasks.push_front(i);
                    }
                    p.retries += 1;
                    self.tx
                        .send(p.update("retrying piece on another source"))
                        .await?;
                }
            }
        }
        if !tasks.is_empty() {
            return Err(last_error.unwrap_or_else(|| anyhow::anyhow!("no available sources")))
                .context("no healthy source for remaining pieces");
        }
        Ok(())
    }
}

impl Network {
    pub async fn fetch(
        &self,
        store: &Store,
        name: &str,
        links: &Value,
        replace: bool,
        tx: Sender<Value>,
    ) -> Result<()> {
        let list = tickets(links)?;
        let c = list
            .first()
            .context("fetch needs a trusted ticket")?
            .content
            .clone();
        let m = Model {
            name: crate::store::normalize(name)?,
            size: c.size,
            digest: c.digest.clone(),
            ..Model::default()
        };
        store.check_destination(&m.name, replace).await?;
        self.run(store, &m, list, None, &tx).await?;
        tx.send(json!({"status":"writing manifest"})).await?;
        store.put_checked(m, replace).await?;
        tx.send(json!({"status":"success"})).await?;
        Ok(())
    }
    /// Explicit tickets must refer to the registry content. Stored contacts
    /// never override a requested model name or an origin's declared digest.
    pub async fn hybrid(
        &self,
        store: &Store,
        m: &Model,
        origin: Origin,
        links: &Value,
        tx: &Sender<Value>,
    ) -> Result<bool> {
        let mut list = tickets(links)?;
        if !self.service.0.enabled {
            ensure!(list.is_empty(), "P2P is disabled");
            return Ok(false);
        }
        ensure!(
            list.iter()
                .all(|t| t.content.digest == m.digest && t.content.size == m.size),
            "ticket does not match the registry model"
        );
        ensure!(
            list.iter().all(|t| t.content == list[0].content),
            "inconsistent explicit peer tables"
        );
        let catalog = match timeout(Duration::from_secs(2), self.service.0.catalog()).await {
            Ok(Ok(contacts)) => contacts,
            _ => {
                tx.send(json!({"status":"ignoring unavailable or invalid peer source file"}))
                    .await?;
                Vec::new()
            }
        };
        let cfg = self.service.0.config();
        for t in catalog.into_iter().chain(cfg.peers.into_values()) {
            if t.content.digest == m.digest
                && t.content.size == m.size
                && list.first().is_none_or(|first| first.content == t.content)
            {
                list.push(t);
            }
        }
        if list.is_empty() {
            return Ok(false);
        }
        match self.run(store, m, list, Some(origin), tx).await {
            Ok(()) => Ok(true),
            Err(e) if !tx.is_closed() => {
                tx.send(json!({"status":"falling back to registry","reason":e.to_string()}))
                    .await?;
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    async fn run(
        &self,
        store: &Store,
        m: &Model,
        list: Vec<Ticket>,
        origin: Option<Origin>,
        tx: &Sender<Value>,
    ) -> Result<()> {
        let s = &self.service.0;
        s.require()?;
        let c = list.first().context("missing ticket")?.content.clone();
        ensure!(
            list.iter().all(|t| t.content == c),
            "all tickets must pin the same model and piece table"
        );
        let _permit = s.slots.try_acquire().context("too many active transfers")?;
        let path = store.path(&c.digest)?;
        let _lock = store.transfer_lock(&c.digest)?;
        let mut p = s.stats.begin(&m.name, &c.digest, c.size);
        let job = async {
            // The registry has already authenticated the model digest. A
            // verified cache hit does not need a UDP socket or a live peer.
            // Direct fetch still requires a live, non-revoked capability.
            if origin.is_some() && cached(&path, &c).await? {
                p.reused = c.size;
                tx.send(p.update("using verified local weight")).await?;
                return Ok(());
            }
            tx.send(p.update("finding peers")).await?;
            let node = self.node().await?;
            let mut unique = HashSet::new();
            let contacts = list
                .into_iter()
                .filter(|t| unique.insert(t.addr.id))
                .take(super::MAX_PEERS);
            // Dial all candidates before the short hybrid deadline. Offline
            // peers must not consume the eight large index-buffer slots.
            let table_slots = tokio::sync::Semaphore::new(8);
            let mut connected = stream::iter(contacts)
                .map(|ticket| {
                    let content = &c;
                    let slots = &table_slots;
                    async move {
                        let peer = node.connect(ticket.addr.clone()).await?;
                        let _permit = slots.acquire().await?;
                        let buf =
                            timeout(Duration::from_secs(15), peer.get(&ticket.cap, None)).await??;
                        content.check_index(&buf)?;
                        Ok::<_, anyhow::Error>((peer, ticket, buf))
                    }
                })
                .buffer_unordered(super::MAX_PEERS);
            let mut seeds = Vec::new();
            let mut index = None;
            // An unreachable contact must not block a healthy source. Allow
            // a short gathering window once one peer supplied a valid table.
            let seconds = match (origin.is_some(), s.relay) {
                (false, _) => 24,
                (true, true) => 8,
                (true, false) => 3,
            };
            let mut deadline = Instant::now() + Duration::from_secs(seconds);
            while let Ok(Some(result)) = timeout_at(deadline, connected.next()).await {
                let Ok((peer, t, data)) = result else {
                    p.retries += 1;
                    continue;
                };
                if index.is_none() {
                    deadline = Instant::now() + Duration::from_millis(750);
                    index = Some(data);
                }
                seeds.push(Source::Seed {
                    peer,
                    id: t.addr.id.to_string(),
                    cap: t.cap,
                });
            }
            drop(connected);
            // The registry can complete a previous partial download even when
            // every seed is now offline. Never use local metadata to authorize
            // a peer-only fetch after access has been revoked.
            let saved = path.with_extension("swarm.hashes");
            let index = match index {
                Some(index) => index,
                None if origin.is_some() && fs::try_exists(&saved).await? => {
                    let mut index = Vec::new();
                    File::open(&saved)
                        .await?
                        .take(32 * c.pieces() as u64 + 1)
                        .read_to_end(&mut index)
                        .await?;
                    c.check_index(&index)?;
                    index
                }
                None => bail!("no reachable peer provided the pinned piece table"),
            };
            if let Some(origin) = origin {
                seeds.push(Source::Registry(origin));
            } else if cached(&path, &c).await? {
                p.reused = c.size;
                tx.send(p.update("using verified local weight")).await?;
                return Ok(());
            }
            super::atomic_write(&saved, &index).await?;
            let mut partial = Partial::open(path, &c).await?;
            let job = PieceJob {
                shared: s,
                sources: &seeds,
                content: &c,
                index: &index,
                tx,
            };
            job.run(&mut partial, &mut p).await?;
            tx.send(p.update("verifying sha256 digest")).await?;
            partial.commit(store, &c).await?;
            let _ = fs::remove_file(saved).await;
            Ok::<(), anyhow::Error>(())
        };
        tokio::select! {
            result=job=>{result?;p.finished=true;Ok(())}
            _=tx.closed()=>bail!("download cancelled")
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hash_cannot_be_moved_between_pieces() {
        let table = [
            Sha256::digest(b"one").to_vec(),
            Sha256::digest(b"two").to_vec(),
        ]
        .concat();
        assert!(valid(&table, 0, b"one"));
        assert!(!valid(&table, 1, b"one"));
        assert!(!valid(&table, 1, b"bad"));
        assert!(!valid(&table, u32::MAX, b"one"));
    }
    #[test]
    fn exact_tail_and_overflow() {
        assert_eq!(piece_len(PIECE + 3, 1).unwrap(), 3);
        assert_eq!(piece_len(PIECE * 2, 1).unwrap(), PIECE as usize);
        assert!(piece_len(PIECE, 1).is_err());
    }
}
