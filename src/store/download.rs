//! Registry-only transfers use bounded parallel reads but append in order.
//! An interrupted transfer is still a contiguous, resumable .partial file.
use super::{Layer, Origin, Store, hash_file};
use anyhow::{Context, Result, bail, ensure};
use futures_util::{StreamExt, stream};
use reqwest::{Response, StatusCode, header};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{env, time::Duration};
use tokio::{
    fs::{self, File},
    io::{AsyncWriteExt, BufWriter},
    sync::mpsc::Sender,
};

const CHUNK: u64 = 4 << 20;

pub(super) fn parallelism() -> Result<usize> {
    match crate::config::var("BURNCLOUD_REGISTRY_PARALLELISM") {
        Err(env::VarError::NotPresent) => Ok(4),
        value => value
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|n| (1..=8).contains(n))
            .context("BURNCLOUD_REGISTRY_PARALLELISM must be in 1..=8"),
    }
}

// Response headers must describe exactly the bytes that will be written.
// In particular, never append a 200 after a server ignored a Range header.
fn validate(r: &Response, offset: u64, n: u64, size: u64) -> Result<()> {
    let headers = r.headers();
    ensure!(
        headers
            .get_all(header::CONTENT_ENCODING)
            .iter()
            .all(|v| v.as_bytes().eq_ignore_ascii_case(b"identity")),
        "encoded registry blob"
    );
    ensure!(
        r.content_length().is_none_or(|len| len == n),
        "unexpected registry response length"
    );
    if r.status() == StatusCode::PARTIAL_CONTENT {
        let expected = format!("bytes {offset}-{}/{}", offset + n - 1, size);
        let mut ranges = headers.get_all(header::CONTENT_RANGE).iter();
        ensure!(
            ranges.next().is_some_and(|v| v == expected.as_str()) && ranges.next().is_none(),
            "registry returned the wrong range"
        );
    } else {
        ensure!(
            r.status() == StatusCode::OK
                && offset == 0
                && n == size
                && !headers.contains_key(header::CONTENT_RANGE),
            "unexpected registry response"
        );
    }
    Ok(())
}

enum Read {
    Piece(Vec<u8>),
    Full(Response),
}

impl Origin {
    async fn read(&self, offset: u64, n: usize) -> Result<Read> {
        ensure!(
            n > 0 && offset < self.size && n as u64 <= self.size - offset,
            "range past end"
        );
        let last = offset + n as u64 - 1;
        let mut r = self.get(offset, Some(last)).await?;
        if r.status() == StatusCode::OK {
            return Ok(Read::Full(r));
        }
        validate(&r, offset, n as u64, self.size)?;
        let mut bytes = Vec::with_capacity(n);
        while let Some(chunk) = r.chunk().await.map_err(reqwest::Error::without_url)? {
            ensure!(chunk.len() <= n - bytes.len(), "registry range too large");
            bytes.extend_from_slice(&chunk);
        }
        ensure!(bytes.len() == n, "incomplete registry range");
        Ok(Read::Piece(bytes))
    }

    // Hybrid pulls can only consume a range matching their piece table.
    pub(crate) async fn range(&self, offset: u64, n: usize) -> Result<Vec<u8>> {
        match self.read(offset, n).await? {
            Read::Piece(bytes) => Ok(bytes),
            Read::Full(_) => bail!("registry does not support ranged reads"),
        }
    }

    async fn segment(&self, offset: u64) -> Result<Read> {
        let n = CHUNK.min(self.size - offset) as usize;
        let mut retries = 0;
        loop {
            let err = match self.read(offset, n).await {
                Ok(data) => return Ok(data),
                Err(err) => err,
            };
            let Some(e) = err.downcast_ref::<reqwest::Error>() else {
                return Err(err);
            };
            match e.status() {
                Some(
                    StatusCode::REQUEST_TIMEOUT
                    | StatusCode::BAD_GATEWAY
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::GATEWAY_TIMEOUT
                    | StatusCode::INTERNAL_SERVER_ERROR,
                ) => {}
                None if e.is_timeout() || e.is_connect() || e.is_body() || e.is_decode() => {}
                _ => return Err(err),
            }
            if retries == 2 {
                return Err(err);
            }
            tokio::time::sleep(Duration::from_millis(250 << retries)).await;
            retries += 1;
        }
    }
}

struct Transfer<'a> {
    store: &'a Store,
    layer: &'a Layer,
    tx: &'a Sender<Value>,
    file: File,
    done: u64,
    hash: Sha256,
}

async fn progress(tx: &Sender<Value>, layer: &Layer, done: u64, parallelism: usize) -> Result<()> {
    tx.send(
        json!({"status":format!("pulling {}",&layer.digest[7..19]),"digest":layer.digest,
        "total":layer.size,"completed":done,"registry_parallelism":parallelism}),
    )
    .await?;
    Ok(())
}

impl Transfer<'_> {
    async fn reset(&mut self) -> Result<()> {
        self.file.set_len(0).await?;
        self.done = 0;
        self.hash = Sha256::new();
        Ok(())
    }

    async fn append(&mut self, bytes: &[u8], parallelism: usize) -> Result<()> {
        self.file.write_all(bytes).await?;
        self.file.flush().await?;
        self.hash.update(bytes);
        self.done += bytes.len() as u64;
        progress(self.tx, self.layer, self.done, parallelism).await
    }

    async fn sequential(&mut self, mut r: Response) -> Result<()> {
        let size = self.layer.size;
        if r.status() == StatusCode::OK {
            validate(&r, 0, size, size)?;
            self.reset().await?;
        } else {
            ensure!(self.done > 0, "unsolicited registry range");
            validate(&r, self.done, size - self.done, size)?;
        }
        let start = self.done;
        progress(self.tx, self.layer, start, 1).await?;
        let mut last = start;
        let mut writer = BufWriter::with_capacity(1024 * 1024, &mut self.file);
        while let Some(chunk) = r.chunk().await.map_err(reqwest::Error::without_url)? {
            if chunk.len() as u64 > size - self.done {
                drop(writer);
                self.file.set_len(start).await?;
                bail!("registry blob exceeds declared size");
            }
            self.hash.update(&chunk);
            writer.write_all(&chunk).await?;
            self.done += chunk.len() as u64;
            if self.done - last >= CHUNK {
                progress(self.tx, self.layer, self.done, 1).await?;
                last = self.done;
            }
        }
        writer.flush().await?;
        ensure!(
            self.done == size,
            "incomplete download, run pull again to resume"
        );
        progress(self.tx, self.layer, self.done, 1).await
    }

    async fn receive(&mut self, origin: &Origin) -> Result<()> {
        let result = self.request(origin).await;
        let status = result
            .as_ref()
            .err()
            .and_then(|e| e.downcast_ref::<reqwest::Error>())
            .and_then(reqwest::Error::status);
        if matches!(
            status,
            Some(StatusCode::RANGE_NOT_SATISFIABLE | StatusCode::NOT_IMPLEMENTED)
        ) {
            // Drop any concurrent reads before retrying a single plain GET
            // against a server that explicitly refuses byte ranges.
            let r = origin.get(0, None).await?;
            ensure!(
                r.status() == StatusCode::OK,
                "expected complete registry response"
            );
            return self.sequential(r).await;
        }
        result
    }

    async fn request(&mut self, origin: &Origin) -> Result<()> {
        let remaining = origin.size - self.done;
        if remaining == 0 {
            return Ok(());
        }
        let width = self.store.parallelism;
        let slots = &self.store.range_jobs;
        if width > 1
            && remaining >= 3 * CHUNK
            && let Ok(_slot) = slots.try_acquire()
        {
            // Probe once. If Range is ignored, consume that response instead
            // of sending multiple requests for copies of the entire file.
            match origin.segment(self.done).await? {
                Read::Full(r) => return self.sequential(r).await,
                Read::Piece(bytes) => self.append(&bytes, 1).await?,
            }
            // buffered() caps both active requests and completed pieces waiting
            // behind a slow offset. Never use unordered writes on this path.
            let mut reads = stream::iter((self.done..origin.size).step_by(CHUNK as usize))
                .map(|offset| origin.segment(offset))
                .buffered(width);
            while let Some(result) = reads.next().await {
                match result? {
                    Read::Piece(bytes) => self.append(&bytes, width).await?,
                    Read::Full(r) => {
                        drop(reads);
                        return self.sequential(r).await;
                    }
                }
            }
            return Ok(());
        }
        let response = origin.get(self.done, None).await?;
        self.sequential(response).await
    }
}

impl Store {
    pub(super) async fn download(
        &self,
        origin: &Origin,
        layer: &Layer,
        tx: &Sender<Value>,
    ) -> Result<()> {
        tokio::select! {
            biased;
            _ = tx.closed() => bail!("download cancelled"),
            result = self.download_inner(origin, layer, tx) => result,
        }
    }

    async fn download_inner(
        &self,
        origin: &Origin,
        layer: &Layer,
        tx: &Sender<Value>,
    ) -> Result<()> {
        let path = self.path(&layer.digest)?;
        if let Ok(mut file) = File::open(&path).await
            && file.metadata().await?.len() == layer.size
            && format!("sha256:{:x}", hash_file(&mut file).await?.finalize()) == layer.digest
        {
            // The caller holds the transfer lock and cleans swarm sidecars.
            // A successful cache hit does not rename away the HTTP prefix.
            let _ = fs::remove_file(path.with_extension("partial")).await;
            return progress(tx, layer, layer.size, 0).await;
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
        if file.metadata().await?.len() > layer.size {
            file.set_len(0).await?;
        }
        let done = file.metadata().await?.len();
        let hash = hash_file(&mut file).await?;
        let mut transfer = Transfer {
            store: self,
            layer,
            tx,
            file,
            done,
            hash,
        };
        // Only an existing prefix justifies one clean retry. A bad digest
        // from a fresh response must fail, never loop or publish that data.
        let mut resumed = done != 0;
        loop {
            transfer.receive(origin).await?;
            ensure!(transfer.done == layer.size, "incomplete registry transfer");
            tx.send(json!({"status":"verifying sha256 digest"})).await?;
            if format!("sha256:{:x}", transfer.hash.finalize_reset()) == layer.digest {
                break;
            }
            transfer.reset().await?;
            ensure!(resumed, "GGUF checksum mismatch");
            resumed = false;
            tx.send(json!({"status":"saved data failed verification, retrying from zero"}))
                .await?;
        }
        transfer.file.sync_all().await?;
        let _guard = self.writes.lock().await;
        fs::rename(part, path).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
