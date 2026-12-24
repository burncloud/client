//! Authenticated QUIC between model peers. A ticket carries the expected public
//! key and a random per-share capability. Neither registry nor API credentials
//! are sent on this protocol. Each stream transfers exactly one object.
use crate::p2p::Service;
use anyhow::{Context, Result, bail, ensure};
use iroh::{
    Endpoint, EndpointAddr, NetReportConfig, RelayMode, SecretKey, TransportAddr,
    endpoint::{
        BindOpts, ConnectOptions, Connection, PortmapperConfig, QuicTransportConfig, RecvStream,
        SendStream, presets,
    },
};
use std::{
    fs,
    io::{ErrorKind, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tempfile::NamedTempFile;
use tokio::{
    io::AsyncReadExt,
    sync::{Mutex, Semaphore},
    task::{JoinHandle, JoinSet},
    time::timeout,
};

// Keep the v1 wire protocol interoperable with existing peers.
const ALPN: &[u8] = b"burncloud/gguf/1";
const LEGACY_ALPN: &[u8] = b"olama/gguf/1";
const HANDSHAKE: Duration = Duration::from_secs(8);
const TRANSFER: Duration = Duration::from_secs(3600);
const IDLE: Duration = Duration::from_secs(30);
const HEARTBEAT: Duration = Duration::from_secs(8);
const PENDING: u8 = 2;
const DENIED: u8 = 1;
const READY: u8 = 0;
const CAP_LEN: usize = 64;
const MAX_PEERS: usize = 32;
const MAX_UPLOADS: usize = 12;
const PER_CONNECTION: usize = 16;
const MAX_ADDRS: usize = 32;

fn response_limit(piece: Option<u32>) -> usize {
    if piece.is_some() { 4 << 20 } else { 32 << 20 }
}

// Publish complete key material atomically. A concurrent opener must either see
// the existing identity or load the winner of persist_noclobber.
fn identity(root: &Path) -> Result<SecretKey> {
    let path = root.join("identity.key");
    if !path.try_exists()? {
        let key = SecretKey::generate();
        let mut file = NamedTempFile::new_in(root)?;
        file.write_all(&key.to_bytes())?;
        file.as_file().sync_all()?;
        match file.persist_noclobber(&path) {
            Ok(_) => return Ok(key),
            Err(e) if e.error.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.error.into()),
        }
    }
    let meta = fs::symlink_metadata(&path)?;
    ensure!(
        meta.is_file() && meta.len() == 32,
        "invalid P2P identity file"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            meta.permissions().mode() & 0o077 == 0,
            "identity.key must be private (chmod 600)"
        );
    }
    let bytes = fs::read(path)?;
    Ok(SecretKey::from_bytes(
        bytes
            .as_slice()
            .try_into()
            .context("invalid identity size")?,
    ))
}

fn listen_ports(root: &Path) -> Result<(u16, u16)> {
    match crate::config::var("BURNCLOUD_P2P_PORT") {
        Ok(value) => {
            let port = value.trim().parse().context("invalid BURNCLOUD_P2P_PORT")?;
            return Ok((port, port));
        }
        Err(std::env::VarError::NotUnicode(_)) => bail!("invalid BURNCLOUD_P2P_PORT"),
        Err(std::env::VarError::NotPresent) => {}
    }
    let saved = match fs::read_to_string(root.join("identity.port")) {
        Ok(value) => value,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok((0, 0)),
        Err(e) => return Err(e.into()),
    };
    let mut values = saved.lines();
    let v4 = values.next().context("missing P2P UDP port")?.parse()?;
    let v6 = values.next().map(str::parse).transpose()?.unwrap_or(v4);
    ensure!(values.next().is_none(), "invalid P2P UDP port file");
    Ok((v4, v6))
}

fn valid_ip(addr: &SocketAddr) -> bool {
    let ip = addr.ip().to_canonical();
    addr.port() != 0
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !matches!(ip, IpAddr::V4(v) if v.is_broadcast() || v.is_link_local())
        && !matches!(ip, IpAddr::V6(v) if v.is_unicast_link_local())
}

fn checked_destination(mut address: EndpointAddr, relay: bool) -> Result<EndpointAddr> {
    ensure!(address.addrs.len() <= MAX_ADDRS, "too many peer addresses");
    // Never use a ticket-supplied HTTP server. In direct mode even a valid
    // production relay hint is stripped; DNS discovery is disabled entirely.
    let allowed = relay.then(|| RelayMode::Default.relay_map());
    address.addrs.retain(|addr| match addr {
        TransportAddr::Ip(ip) => valid_ip(ip),
        TransportAddr::Relay(url) => allowed.as_ref().is_some_and(|map| map.contains(url)),
        _ => false,
    });
    ensure!(
        !address.is_empty(),
        "peer has no usable addresses in current relay mode"
    );
    Ok(address)
}

struct State {
    endpoint: Endpoint,
    relay: bool,
    listener: JoinHandle<()>,
}

impl Drop for State {
    fn drop(&mut self) {
        // Dropping the accept loop drops both levels of JoinSet as well.
        self.listener.abort();
    }
}

#[derive(Clone)]
pub struct Node(Arc<State>);

impl Node {
    pub async fn bind(root: &Path, relay: bool, service: Service) -> Result<Self> {
        fs::create_dir_all(root)?;
        let (port_v4, port_v6) = listen_ports(root)?;
        let config = QuicTransportConfig::builder()
            .max_concurrent_bidi_streams((PER_CONNECTION as u32).into())
            .max_concurrent_uni_streams(0u32.into())
            .datagram_receive_buffer_size(None)
            .receive_window((16u32 << 20).into())
            .send_window(16 << 20)
            .build();
        let mut builder = Endpoint::builder(presets::Minimal)
            .secret_key(identity(root)?)
            .alpns(vec![ALPN.to_vec(), LEGACY_ALPN.to_vec()])
            .transport_config(config)
            .portmapper_config(PortmapperConfig::Disabled)
            .clear_ip_transports()
            .bind_addr((Ipv4Addr::UNSPECIFIED, port_v4))?
            .bind_addr_with_opts(
                (Ipv6Addr::UNSPECIFIED, port_v6),
                BindOpts::default().set_is_required(false),
            )?;
        builder = if relay {
            builder.relay_mode(RelayMode::Default)
        } else {
            builder
                .relay_mode(RelayMode::Disabled)
                .net_report_config(NetReportConfig::minimal())
        };
        let endpoint = builder
            .bind()
            .await
            .context("cannot bind P2P UDP port; choose another BURNCLOUD_P2P_PORT")?;
        // The OS chooses independent ephemeral ports for IPv4 and IPv6.
        // Preserve both so previously issued tickets survive a restart.
        let sockets = endpoint.bound_sockets();
        let v4 = sockets
            .iter()
            .find(|a| a.is_ipv4())
            .context("missing P2P IPv4 socket")?;
        let v6 = sockets
            .iter()
            .find(|a| a.is_ipv6())
            .map_or(port_v6, SocketAddr::port);
        let ports = format!("{}\n{v6}\n", v4.port());
        let port_file = root.join("identity.port");
        if !fs::read_to_string(&port_file).is_ok_and(|old| old == ports) {
            let mut tmp = NamedTempFile::new_in(root)?;
            tmp.write_all(ports.as_bytes())?;
            tmp.as_file().sync_all()?;
            tmp.persist(port_file)?;
        }

        if relay {
            // A temporary relay outage must not prevent local transfers.
            let _ = timeout(Duration::from_secs(5), endpoint.online()).await;
        } else {
            // Interface enumeration may finish just after bind.
            let _ = timeout(Duration::from_millis(500), async {
                while endpoint.addr().ip_addrs().next().is_none() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await;
        }
        let listener = tokio::spawn(accept(endpoint.clone(), service));
        Ok(Self(Arc::new(State {
            endpoint,
            relay,
            listener,
        })))
    }

    pub fn address(&self) -> EndpointAddr {
        let ep = &self.0.endpoint;
        let addr = ep.addr();
        let mut result = EndpointAddr::from_parts(
            ep.id(),
            addr.addrs
                .into_iter()
                .filter(|a| {
                    matches!(a, TransportAddr::Ip(ip) if valid_ip(ip))
                        || (self.0.relay && a.is_relay())
                })
                .take(MAX_ADDRS - 1),
        );
        if !result.ip_addrs().any(|ip| ip.is_ipv4())
            && let Some(socket) = ep.bound_sockets().into_iter().find(SocketAddr::is_ipv4)
        {
            result =
                result.with_ip_addr(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), socket.port()));
        }
        result
    }

    pub async fn connect(&self, addr: EndpointAddr) -> Result<Peer> {
        let addr = checked_destination(addr, self.0.relay)?;
        ensure!(
            addr.id != self.0.endpoint.id(),
            "cannot download from this node itself"
        );
        let connection = self.dial(&addr).await?;
        Ok(Peer(Arc::new(Session {
            node: self.clone(),
            addr,
            connection: Mutex::new(connection),
        })))
    }

    async fn dial(&self, addr: &EndpointAddr) -> Result<Connection> {
        let options = ConnectOptions::new().with_additional_alpns(vec![LEGACY_ALPN.to_vec()]);
        let connection = timeout(HANDSHAKE, async {
            let connecting = self
                .0
                .endpoint
                .connect_with_opts(addr.clone(), ALPN, options)
                .await?;
            Ok::<Connection, anyhow::Error>(connecting.await?)
        })
        .await
        .context("peer handshake timed out")??;
        ensure!(connection.remote_id() == addr.id, "incorrect peer identity");
        Ok(connection)
    }
}

struct Session {
    node: Node,
    addr: EndpointAddr,
    connection: Mutex<Connection>,
}

#[derive(Clone)]
pub struct Peer(Arc<Session>);

impl Peer {
    pub fn route(&self) -> String {
        let Ok(connection) = self.0.connection.try_lock() else {
            return "unknown".to_owned();
        };
        match connection.paths().iter().find(|p| p.is_selected()) {
            Some(p) if p.is_ip() => "direct",
            Some(p) if p.is_relay() => "relay",
            _ => "unknown",
        }
        .to_owned()
    }

    // Local download pacing may leave a session unused beyond the seeder's
    // idle timeout. Only reconnect under the lock, never hold it during I/O on
    // an existing stream. Concurrent downloads share the new connection.
    async fn connection(&self) -> Result<Connection> {
        let mut current = self.0.connection.lock().await;
        if current.close_reason().is_some() {
            *current = self.0.node.dial(&self.0.addr).await?;
        }
        Ok(current.clone())
    }

    pub async fn get(&self, cap: &str, piece: Option<u32>) -> Result<Vec<u8>> {
        ensure!(valid_cap(cap), "invalid P2P capability");
        timeout(TRANSFER, async {
            let connection = timeout(IDLE, self.connection()).await??;
            let (mut send, recv) = timeout(IDLE, connection.open_bi()).await??;
            send.write_all(cap.as_bytes()).await?;
            if let Some(index) = piece {
                send.write_all(&index.to_be_bytes()).await?;
            }
            send.finish()?;
            receive(recv, piece).await
        })
        .await
        .context("peer response timed out")?
    }
}

async fn receive(mut recv: RecvStream, piece: Option<u32>) -> Result<Vec<u8>> {
    let mut remaining = TRANSFER.as_secs() / HEARTBEAT.as_secs();
    loop {
        let mut status = [0];
        timeout(IDLE, recv.read_exact(&mut status))
            .await
            .context("peer inactive")??;
        match status[0] {
            READY => break,
            PENDING if remaining > 0 => remaining -= 1,
            DENIED => bail!("peer declined this request"),
            _ => bail!("invalid peer response"),
        }
    }
    let limit = response_limit(piece);
    // Read directly into the destination. One extra byte distinguishes a
    // full-size object from an oversized one without waiting for its FIN.
    let mut body = recv.take(limit as u64 + 1);
    let initial = if piece.is_some() { limit } else { 64 << 10 };
    let mut data = Vec::with_capacity(initial + 1);
    while timeout(IDLE, body.read_buf(&mut data))
        .await
        .context("peer stalled")??
        != 0
    {
        ensure!(data.len() <= limit, "oversized peer response");
    }
    Ok(data)
}

fn valid_cap(cap: &str) -> bool {
    cap.len() == CAP_LEN
        && cap
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

// The request is a 64-byte hex capability optionally followed by one big-endian
// u32 piece index. FIN delimits the request. The response has zero or more
// PENDING bytes, then DENIED or READY and data up to FIN. Never forward local
// errors (e.g. file names) to remote peers.
fn decode(request: &[u8]) -> Result<(&str, Option<u32>)> {
    let (cap, index) = request
        .split_at_checked(CAP_LEN)
        .context("short capability")?;
    let cap = std::str::from_utf8(cap)?;
    ensure!(valid_cap(cap), "malformed capability");
    let piece = if index.is_empty() {
        None
    } else {
        Some(u32::from_be_bytes(index.try_into()?))
    };
    Ok((cap, piece))
}

async fn answer(
    service: Service,
    slots: Arc<Semaphore>,
    mut send: SendStream,
    mut recv: RecvStream,
) -> Result<()> {
    let request = timeout(Duration::from_secs(5), recv.read_to_end(CAP_LEN + 4)).await??;
    let (cap, piece) = decode(&request)?;
    // Admission and bandwidth pacing can take longer than the inactivity
    // timeout. Keep this single future alive across heartbeats. A STOP_SENDING
    // or a lost connection immediately cancels it and frees the upload slot.
    let prepare = async {
        let permit = slots.acquire().await?;
        let data = service.serve(cap, piece).await?;
        ensure!(data.len() <= response_limit(piece), "oversized object");
        Ok::<_, anyhow::Error>((permit, data))
    };
    let stopped = send.stopped();
    tokio::pin!(prepare, stopped);
    let prepared = loop {
        tokio::select! {
            biased;
            _ = &mut stopped => return Ok(()),
            result = &mut prepare => break result,
            _ = tokio::time::sleep(HEARTBEAT) => {
                timeout(IDLE, send.write_all(&[PENDING])).await??;
            }
        }
    };
    let Ok((_permit, data)) = prepared else {
        timeout(IDLE, send.write_all(&[DENIED])).await??;
        send.finish()?;
        return Ok(());
    };
    timeout(IDLE, send.write_all(&[READY])).await??;
    // Ownership of the object moves to QUIC without copying the whole piece.
    let mut chunks = &mut [data.into()][..];
    while !chunks.is_empty() {
        timeout(IDLE, send.write_many_chunks(&mut chunks)).await??;
    }
    send.finish()?;
    // Keep the upload slot until the receiver acknowledges or cancels.
    timeout(IDLE, stopped).await??;
    Ok(())
}

async fn serve_connection(conn: Connection, service: Service, slots: Arc<Semaphore>) {
    let mut streams = JoinSet::new();
    loop {
        tokio::select! {
            _ = streams.join_next(), if !streams.is_empty() => {}
            incoming = conn.accept_bi(), if streams.len() < PER_CONNECTION => {
                let Ok((send, recv)) = incoming else { break };
                let request = answer(service.clone(), slots.clone(), send, recv);
                streams.spawn(timeout(TRANSFER, request));
            }
            _ = tokio::time::sleep(Duration::from_secs(90)), if streams.is_empty() => break,
        }
    }
    conn.close(0u32.into(), b"session ended");
}

async fn accept(endpoint: Endpoint, service: Service) {
    let mut sessions = JoinSet::new();
    let slots = Arc::new(Semaphore::new(MAX_UPLOADS));
    loop {
        tokio::select! {
            _ = sessions.join_next(), if !sessions.is_empty() => {}
            attempt = endpoint.accept() => {
                let Some(attempt) = attempt else { break };
                if sessions.len() >= MAX_PEERS {
                    attempt.refuse();
                    continue;
                }
                let service = service.clone();
                let slots = slots.clone();
                sessions.spawn(async move {
                    if let Ok(Ok(conn)) = timeout(HANDSHAKE, attempt).await {
                        serve_connection(conn, service, slots).await;
                    }
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stable_identity_does_not_replace_damaged_keys() -> Result<()> {
        let root = tempfile::tempdir()?;
        let first = identity(root.path())?.public();
        assert_eq!(identity(root.path())?.public(), first);
        fs::write(root.path().join("identity.key"), b"corrupt")?;
        assert!(identity(root.path()).is_err());
        Ok(())
    }

    #[test]
    fn reject_malformed_frames_and_invalid_target_urls() -> Result<()> {
        let cap = "0".repeat(CAP_LEN);
        assert_eq!(decode(cap.as_bytes())?, (cap.as_str(), None));
        let mut request = cap.into_bytes();
        request.extend_from_slice(&1234_u32.to_be_bytes());
        assert_eq!(decode(&request)?.1, Some(1234));
        assert!(decode(&request[..66]).is_err());
        request[32] = 0;
        assert!(decode(&request).is_err());

        let id = SecretKey::generate().public();
        let url = RelayMode::Default.relay_map().urls::<Vec<_>>().remove(0);
        let known = EndpointAddr::new(id).with_relay_url(url);
        assert!(checked_destination(known.clone(), false).is_err());
        assert_eq!(checked_destination(known.clone(), true)?, known);
        let address = EndpointAddr::new(id).with_relay_url("https://127.0.0.1/".parse()?);
        assert!(checked_destination(address.clone(), true).is_err());
        let address = address.with_ip_addr("127.0.0.1:2222".parse()?);
        for relay in [true, false] {
            let permitted = checked_destination(address.clone(), relay)?;
            assert!(permitted.relay_urls().next().is_none());
            assert_eq!(permitted.ip_addrs().count(), 1);
        }
        Ok(())
    }
}
