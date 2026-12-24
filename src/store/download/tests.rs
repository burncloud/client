use super::{CHUNK, Layer, Origin, Store};
use crate::store::{MODEL, Registry, Source, digest};
use anyhow::{Result, ensure};
use axum::{
    Router,
    body::Bytes,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use std::{
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};
use tempfile::{TempDir, tempdir};
use tokio::{fs, sync::mpsc, task::JoinHandle, time::timeout};

const BLOCK: usize = CHUNK as usize;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Normal,
    OutOfOrder,
    Stalled,
    Ignore,
    Refuse,
    BadRange,
    Corrupt,
    BusyOnce,
    Unavailable,
    Throttled,
}

struct Server {
    data: Bytes,
    mode: Mode,
    received: Mutex<Vec<String>>,
    active: AtomicUsize,
    max_active: AtomicUsize,
    failures: AtomicUsize,
    window: tokio::sync::Barrier,
    waiting: tokio::sync::Notify,
}

impl Server {
    fn new(mode: Mode) -> Self {
        // A short final range and different contents at every offset.
        static DATA: OnceLock<Bytes> = OnceLock::new();
        let data = DATA.get_or_init(|| {
            let mut v = vec![0; BLOCK * 4 + 123];
            for (i, part) in v.chunks_mut(BLOCK).enumerate() {
                part.fill(i as u8);
            }
            Bytes::from(v)
        });
        Self {
            data: data.clone(),
            mode,
            received: Mutex::default(),
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            failures: AtomicUsize::new(0),
            window: tokio::sync::Barrier::new(2),
            waiting: tokio::sync::Notify::new(),
        }
    }

    async fn read(&self, headers: HeaderMap) -> Response {
        if headers
            .get(header::AUTHORIZATION)
            .is_none_or(|h| h != "Bearer test-only")
            || headers
                .get(header::ACCEPT_ENCODING)
                .is_none_or(|h| h != "identity")
        {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let range = headers
            .get(header::RANGE)
            .map(|h| h.to_str().unwrap())
            .unwrap_or_default();
        self.received.lock().unwrap().push(range.to_owned());
        let size = self.data.len();
        if range.is_empty() || self.mode == Mode::Ignore {
            if self.mode == Mode::Throttled {
                delay(size).await;
            }
            return self.data.clone().into_response();
        }
        if self.mode == Mode::Refuse {
            return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
        }
        let (a, b) = range
            .strip_prefix("bytes=")
            .unwrap()
            .split_once('-')
            .unwrap();
        let start = a.parse::<usize>().unwrap();
        let end = b.parse::<usize>().unwrap_or(size - 1);
        if start == BLOCK && matches!(self.mode, Mode::BusyOnce | Mode::Unavailable) {
            let n = self.failures.fetch_add(1, SeqCst);
            if n == 0 || self.mode == Mode::Unavailable {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        }
        let active = self.active.fetch_add(1, SeqCst) + 1;
        self.max_active.fetch_max(active, SeqCst);
        if self.mode == Mode::Throttled {
            delay(end - start + 1).await;
        } else if self.mode == Mode::OutOfOrder && (start == BLOCK || start == 2 * BLOCK) {
            // The first two post-probe requests must overlap regardless of
            // which connection the operating system schedules first.
            self.window.wait().await;
            if start == BLOCK {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        } else if self.mode == Mode::Stalled && start == BLOCK {
            self.waiting.notify_one();
            std::future::pending::<()>().await;
        }
        self.active.fetch_sub(1, SeqCst);
        let extent = if self.mode == Mode::BadRange && start > 0 {
            // Same starting offset, but an untrustworthy complete length.
            format!("bytes {start}-{end}/{}", size + 1)
        } else {
            format!("bytes {start}-{end}/{size}")
        };
        let bytes = if self.mode == Mode::Corrupt && start == BLOCK {
            Bytes::from(vec![0xff; end + 1 - start])
        } else {
            self.data.slice(start..=end)
        };
        (
            StatusCode::PARTIAL_CONTENT,
            [(header::CONTENT_RANGE, extent)],
            bytes,
        )
            .into_response()
    }
}

async fn delay(bytes: usize) {
    // Simulate a separate 8 MiB/s limit on each HTTP request.
    tokio::time::sleep(Duration::from_secs_f64(bytes as f64 / (BLOCK * 2) as f64)).await;
}

struct Fixture {
    _dir: TempDir,
    task: JoinHandle<std::io::Result<()>>,
    server: Arc<Server>,
    store: Store,
    origin: Origin,
    layer: Layer,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Fixture {
    async fn new(mode: Mode, width: usize) -> Result<Self> {
        let server = Arc::new(Server::new(mode));
        let handler = server.clone();
        let app = Router::new().route(
            "/weight",
            get(move |headers: HeaderMap| {
                let server = handler.clone();
                async move { server.read(headers).await }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let dir = tempdir()?;
        let mut store = Store::new(dir.path().into())?;
        let mut registry = Registry::new(Some(&base), Some("test-only".into()))?;
        registry.client = reqwest::Client::builder().no_proxy().build()?;
        store.parallelism = width;
        let layer = Layer {
            media_type: MODEL.into(),
            digest: digest(&server.data),
            size: server.data.len() as u64,
        };
        let origin = Origin {
            source: Source::Registry(registry),
            url: format!("{base}/weight"),
            size: layer.size,
        };
        let task = tokio::spawn(async move { axum::serve(listener, app).await });
        Ok(Self {
            _dir: dir,
            task,
            server,
            store,
            origin,
            layer,
        })
    }
    fn blob(&self) -> std::path::PathBuf {
        self.store.path(&self.layer.digest).unwrap()
    }
    fn partial(&self) -> std::path::PathBuf {
        self.blob().with_extension("partial")
    }
    async fn download(&self) -> Result<()> {
        let _lock = self.store.transfer_lock(&self.layer.digest)?;
        let (tx, _rx) = mpsc::channel(32);
        timeout(
            Duration::from_secs(60),
            self.store.download(&self.origin, &self.layer, &tx),
        )
        .await??;
        Ok(())
    }
    async fn verify(&self) -> Result<()> {
        ensure!(
            fs::read(self.blob()).await? == self.server.data,
            "wrong final bytes"
        );
        assert!(!self.partial().exists());
        Ok(())
    }
}

#[tokio::test]
async fn parallel_reads_append_in_order_and_reuse_cached_blobs() -> Result<()> {
    let fixture = Fixture::new(Mode::OutOfOrder, 2).await?;
    fixture.download().await?;
    fixture.verify().await?;
    assert_eq!(fixture.server.max_active.load(SeqCst), 2);
    fs::write(fixture.partial(), b"interrupted").await?;
    fixture.download().await?;
    assert!(!fixture.partial().exists());
    let received = fixture.server.received.lock().unwrap();
    assert_eq!(received.len(), 5);
    assert_eq!(received[0], format!("bytes=0-{}", BLOCK - 1));
    Ok(())
}

#[tokio::test]
async fn range_ignored_or_rejected_restarts_once_without_appending() -> Result<()> {
    for mode in [Mode::Ignore, Mode::Refuse] {
        let f = Fixture::new(mode, 4).await?;
        fs::write(f.partial(), b"old").await?;
        f.download().await?;
        f.verify().await?;
        let requests = f.server.received.lock().unwrap();
        assert_eq!(requests[0], format!("bytes=3-{}", BLOCK + 2));
        if mode == Mode::Ignore {
            assert_eq!(requests.len(), 1);
        } else {
            assert_eq!(requests.len(), 2);
            assert!(requests[1].is_empty());
        }
    }
    Ok(())
}

#[tokio::test]
async fn malformed_ranges_preserve_only_the_contiguous_prefix() -> Result<()> {
    for width in [1, 4] {
        let f = Fixture::new(Mode::BadRange, width).await?;
        if width == 1 {
            fs::write(f.partial(), &f.server.data[..BLOCK]).await?;
        }
        let err = f.download().await.unwrap_err().to_string();
        assert!(err.contains("wrong range"), "{err}");
        assert!(!f.blob().exists());
        assert_eq!(fs::read(f.partial()).await?, f.server.data[..BLOCK]);
    }
    Ok(())
}

#[tokio::test]
async fn wrong_digest_resets_partial_and_never_publishes() -> Result<()> {
    let f = Fixture::new(Mode::Corrupt, 3).await?;
    let err = f.download().await.unwrap_err().to_string();
    assert!(err.contains("checksum mismatch"), "{err}");
    assert_eq!(fs::metadata(f.partial()).await?.len(), 0);
    assert!(!f.blob().exists());
    Ok(())
}

#[tokio::test]
async fn transient_retries_are_bounded_and_resumption_starts_at_the_gap() -> Result<()> {
    let f = Fixture::new(Mode::BusyOnce, 2).await?;
    f.download().await?;
    f.verify().await?;
    assert_eq!(f.server.failures.load(SeqCst), 2);
    let f = Fixture::new(Mode::Unavailable, 2).await?;
    let err = f.download().await.unwrap_err().to_string();
    assert!(err.contains("503") && !err.contains("test-only"), "{err}");
    assert_eq!(f.server.failures.load(SeqCst), 3);
    assert_eq!(fs::metadata(f.partial()).await?.len(), BLOCK as u64);
    assert!(!f.blob().exists());
    // A transient outage leaves a genuine prefix. Resume with another origin.
    let recovered = Fixture::new(Mode::Normal, 2).await?;
    fs::copy(f.partial(), recovered.partial()).await?;
    recovered.download().await?;
    recovered.verify().await?;
    assert_eq!(
        recovered.server.received.lock().unwrap()[0],
        format!("bytes={BLOCK}-{}", 2 * BLOCK - 1)
    );
    Ok(())
}

#[tokio::test]
async fn completed_but_damaged_partial_is_never_reused() -> Result<()> {
    let f = Fixture::new(Mode::Normal, 4).await?;
    let mut data = f.server.data.to_vec();
    data[17] ^= 1;
    fs::write(f.partial(), data).await?;
    f.download().await?;
    f.verify().await?;
    assert!(f.server.received.lock().unwrap()[0].starts_with("bytes=0-"));
    Ok(())
}

#[tokio::test]
async fn client_disconnect_cancels_stalled_ranges_and_keeps_prefix() -> Result<()> {
    let f = Fixture::new(Mode::Stalled, 2).await?;
    let (tx, rx) = mpsc::channel(32);
    let download = f.store.download(&f.origin, &f.layer, &tx);
    let disconnect = async {
        f.server.waiting.notified().await;
        drop(rx);
    };
    // The stalled request would otherwise wait for an HTTP read timeout.
    let (result, ()) = timeout(Duration::from_secs(15), async {
        tokio::join!(download, disconnect)
    })
    .await?;
    assert!(result.unwrap_err().to_string().contains("cancelled"));
    assert!(!f.blob().exists());
    assert_eq!(fs::metadata(f.partial()).await?.len(), BLOCK as u64);
    Ok(())
}

#[tokio::test]
#[ignore = "isolated local 8 MiB/s per-request simulation, run in release mode"]
async fn compare_http_parallelism() -> Result<()> {
    for width in [1, 4, 4, 1, 1, 4] {
        let f = Fixture::new(Mode::Throttled, width).await?;
        let start = Instant::now();
        f.download().await?;
        let seconds = start.elapsed().as_secs_f64();
        f.verify().await?;
        println!(
            "HTTP width={width} duration={seconds:.3}s speed={:.2} MiB/s",
            f.layer.size as f64 / 1048576.0 / seconds
        );
    }
    Ok(())
}
