use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};

#[allow(unused_imports)]
use anyhow::{Context, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf, ReadHalf, WriteHalf};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;
use tracing::{debug, info, warn};

use crate::config::{ListenerRule, Protocol, ProxyTarget};
use crate::http_rewrite::{
    http_request_host, http_request_path, is_likely_http_request, rewrite_http_request,
    rewrite_http_response,
};
use crate::proxy_protocol::{build_proxy_v2_header, parse_proxy_chain};
use crate::runtime::{AppRuntime, PerformanceMetrics};
use crate::tcp_tuning::apply_tcp_low_latency;
#[cfg(target_os = "linux")]
use crate::tcp_tuning::{
    adapt_client_tcp_for_link_quality, rearm_tcp_quickack, AdaptiveLinkState,
};
use crate::tls_config::{certificate_stamp, resolve_tls_acceptor};

mod trusted_http;

const INITIAL_CLIENT_DATA_TIMEOUT_MSG: &str = "timed out waiting for initial client data";
// Keep initial reads compact so thousands of idle/game connections do not pin
// megabytes of heap memory (critical on low-RAM relay hosts).
const INITIAL_READ_BUFFER_SIZE: usize = 16 * 1024;
// 64 KiB for interactive game relays (Minecraft TCP): fits in CPU L2 cache,
// avoids heap/swap thrashing, and prevents user-space bufferbloat.
const GAME_RELAY_BUFFER_SIZE: usize = 64 * 1024;
// 256 KiB for HTTP/bulk relays: high throughput without 3 MiB/connection RAM bloat.
const HTTP_RELAY_BUFFER_SIZE: usize = 256 * 1024;

trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T> AsyncStream for T where T: AsyncRead + AsyncWrite + Unpin + Send {}
type BoxedStream = Box<dyn AsyncStream>;

/// Avoids dynamic dispatch and `tokio::io::split` mutex overhead on plain TCP
/// relays while still supporting TLS streams uniformly.
enum ProxyStream {
    Plain(TcpStream),
    Tls(BoxedStream),
}

impl ProxyStream {
    fn into_boxed(self) -> BoxedStream {
        match self {
            ProxyStream::Plain(s) => Box::new(s),
            ProxyStream::Tls(s) => s,
        }
    }
}

impl AsyncRead for ProxyStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            ProxyStream::Plain(s) => Pin::new(s).poll_read(cx, buf),
            ProxyStream::Tls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for ProxyStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            ProxyStream::Plain(s) => Pin::new(s).poll_write(cx, buf),
            ProxyStream::Tls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            ProxyStream::Plain(s) => Pin::new(s).poll_flush(cx),
            ProxyStream::Tls(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            ProxyStream::Plain(s) => Pin::new(s).poll_shutdown(cx),
            ProxyStream::Tls(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

pub async fn start_tcp_proxy(
    rule: Arc<ListenerRule>,
    runtime: Arc<AppRuntime>,
    listener: TcpListener,
) -> Result<()> {
    let bind = listener.local_addr()?;
    let mut tls_acceptor = resolve_tls_acceptor(rule.https.as_ref())?;
    let mut tls_stamp = certificate_stamp(rule.https.as_ref());
    let mut certificate_reload = tokio::time::interval(Duration::from_secs(60));

    info!(
        "{} listening on {bind}",
        if tls_acceptor.is_some() {
            "HTTPS"
        } else {
            "TCP"
        }
    );

    loop {
        let (client, client_addr) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(pair) => pair,
                Err(err) => {
                    warn!("TCP accept error on {bind}: {err}; backing off briefly");
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    continue;
                }
            },
            _ = certificate_reload.tick(), if tls_acceptor.is_some() => {
                let https_cfg = rule.https.clone();
                let prev_stamp = tls_stamp;
                let reload_res = tokio::task::spawn_blocking(move || {
                    let stamp = certificate_stamp(https_cfg.as_ref());
                    if stamp.is_some() && stamp != prev_stamp {
                        Some((stamp, resolve_tls_acceptor(https_cfg.as_ref())))
                    } else {
                        None
                    }
                })
                .await;
                if let Ok(Some((stamp, acceptor_res))) = reload_res {
                    match acceptor_res {
                        Ok(Some(acceptor)) => {
                            tls_acceptor = Some(acceptor);
                            tls_stamp = stamp;
                            info!("Reloaded renewed HTTPS certificate on {bind}");
                        }
                        Ok(None) => {}
                        Err(error) => warn!("Keeping active HTTPS certificate on {bind}: {error:#}"),
                    }
                }
                continue;
            }
        };
        if runtime.ip_block.is_blocked(client_addr.ip()) {
            debug!("IP block: dropped TCP connection from {client_addr}");
            continue;
        }
        let tcp_ddos_permit = match runtime.ddos_guard.tcp_connection_opened(client_addr.ip()) {
            Ok(permit) => permit,
            Err(reason) => {
                warn!(
                    "DDoS guard dropped TCP connection from {client_addr}: {}",
                    reason.as_str()
                );
                continue;
            }
        };
        let interactive = rule.http_mappings.is_empty();
        apply_tcp_low_latency(&client, interactive, "tcp listener client");
        let rule = Arc::clone(&rule);
        let runtime = Arc::clone(&runtime);
        let tls_acceptor = tls_acceptor.clone();
        tokio::spawn(async move {
            let _tcp_ddos_permit = tcp_ddos_permit;
            let client: Result<ProxyStream> = match tls_acceptor {
                Some(acceptor) => match timeout(
                    runtime.timeouts.initial_client_data,
                    acceptor.accept(client),
                )
                .await
                {
                    Ok(Ok(stream)) => Ok(ProxyStream::Tls(Box::new(stream) as BoxedStream)),
                    Ok(Err(err)) => Err(err.into()),
                    Err(_) => Err(anyhow::anyhow!("TLS handshake timed out")),
                },
                None => Ok(ProxyStream::Plain(client)),
            };
            let result = match client {
                Ok(client) => {
                    runtime.metrics.tcp_session_opened();
                    let result =
                        handle_client(client, client_addr, Arc::clone(&rule), Arc::clone(&runtime))
                            .await;
                    runtime.metrics.tcp_session_closed();
                    result
                }
                Err(err) => Err(err),
            };
            if let Err(err) = result {
                let msg = format!("{err:#}");

                if is_benign_disconnect(&msg) {
                    debug!("TCP connection {client_addr} closed: {msg}");
                } else {
                    warn!("TCP connection {client_addr} ended: {msg}");
                }
            }
        });
    }
}

fn is_benign_disconnect(msg: &str) -> bool {
    msg.contains(INITIAL_CLIENT_DATA_TIMEOUT_MSG)
        || msg.contains("Connection reset by peer")
        || msg.contains("Broken pipe")
        || msg.contains("Connection refused")
        || msg.contains("Connection aborted")
        || msg.contains("An existing connection was forcibly closed")
        || msg.contains("An established connection was aborted")
        || msg.contains("forcibly closed by the remote host")
        || msg.contains("timed out")
}

async fn handle_client(
    mut client: ProxyStream,
    client_addr: SocketAddr,
    rule: Arc<ListenerRule>,
    runtime: Arc<AppRuntime>,
) -> Result<()> {
    let mut first_buf = vec![0u8; INITIAL_READ_BUFFER_SIZE];
    let first_len = timeout(
        runtime.timeouts.initial_client_data,
        client.read(&mut first_buf),
    )
    .await
    .context(INITIAL_CLIENT_DATA_TIMEOUT_MSG)??;
    if first_len == 0 {
        return Ok(());
    }
    first_buf.truncate(first_len);
    // Only active rewriting needs a request line for routing. Passive diagnostics
    // must not wait for headers (the first bytes may be a TLS handshake).
    if !rule.uses_raknet_udp()
        && rule.nethernet_advertise_host.is_some()
        && [b"GET".as_slice(), b"POST".as_slice()]
            .iter()
            .any(|method| first_buf.starts_with(method) || method.starts_with(&first_buf))
    {
        timeout(runtime.timeouts.initial_client_data, async {
            while !first_buf.contains(&b'\n') {
                if first_buf.len() >= 4096 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "signaling headers too large",
                    ));
                }
                let mut buf = [0; 4096];
                let n = client.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                first_buf.extend_from_slice(&buf[..n]);
            }
            Ok::<_, io::Error>(())
        })
        .await
        .context(INITIAL_CLIENT_DATA_TIMEOUT_MSG)??;
    }

    let host_routing = rule
        .http_mappings
        .iter()
        .any(|mapping| mapping.hostname.is_some());
    if !rule.http_mappings.is_empty() {
        timeout(runtime.timeouts.initial_client_data, async {
            while !first_buf.windows(4).any(|window| window == b"\r\n\r\n") {
                anyhow::ensure!(first_buf.len() < 32768, "HTTP routing headers too large");
                let mut chunk = [0; 4096];
                let n = client.read(&mut chunk).await?;
                anyhow::ensure!(n != 0, "incomplete HTTP routing request");
                first_buf.extend_from_slice(&chunk[..n]);
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context(INITIAL_CLIENT_DATA_TIMEOUT_MSG)??;
    }

    let mut original_client = client_addr;
    let parsed =
        parse_proxy_chain(&first_buf).unwrap_or_else(|_| crate::proxy_protocol::ParsedProxyChain {
            headers: Vec::new(),
            payload_offset: 0,
        });
    if let Some(first_header) = parsed.headers.first() {
        original_client = SocketAddr::new(first_header.source_address, first_header.source_port);
        debug!(
            "TCP incoming PROXY header original={} destination={}:{}",
            original_client, first_header.destination_address, first_header.destination_port
        );
    }
    // Public HTTP routers take client identity only from the accepted socket.
    // An HTTP client must never spoof a backend IP by sending its own PROXY preface.
    anyhow::ensure!(
        !host_routing || parsed.headers.is_empty(),
        "incoming PROXY is not accepted on HTTP host routers"
    );
    let initial_payload = &first_buf[parsed.payload_offset..];
    let forwarded_proto = if rule.https.as_ref().is_some_and(|https| https.enabled) {
        "https"
    } else {
        "http"
    };

    let request_host = if host_routing {
        http_request_host(initial_payload)?
    } else {
        None
    };
    anyhow::ensure!(
        !host_routing || (request_host.is_some() && http_request_path(initial_payload).is_some()),
        "HTTP Host is required for hostname routing"
    );
    let request_path = http_request_path(initial_payload);
    let selected = rule.http_mapping_for_request(request_path.as_deref(), request_host.as_deref());
    if rule.requires_explicit_mapping(selected) {
        client
            .write_all(b"HTTP/1.1 421 Misdirected Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await?;
        client.shutdown().await?;
        return Ok(());
    }
    if let Some(mapping) = selected.filter(|m| m.protects_identity()) {
        // Never pass this connection to the raw splice, including pipelined bytes.
        anyhow::ensure!(
            host_routing && parsed.payload_offset == 0 && !rule.haproxy,
            "trusted HTTP forwarding requires a direct transport peer and HTTP origin"
        );
        return trusted_http::serve(
            client.into_boxed(),
            first_buf,
            client_addr,
            &rule,
            mapping,
            &runtime,
        )
        .await;
    }
    let mapped_targets = rule.http_targets_for_request(
        Protocol::Tcp,
        request_path.as_deref(),
        request_host.as_deref(),
    );
    let targets = if mapped_targets.is_empty() {
        rule.targets_for(Protocol::Tcp)
    } else {
        mapped_targets
    };
    let interactive = rule.http_mappings.is_empty();
    let mut last_error = None;

    for target in targets {
        let target_port = match target.tcp {
            Some(port) => port,
            None => continue,
        };

        let target_addr = match resolve_target_addr(&target.host, target_port).await {
            Ok(addr) => addr,
            Err(err) => {
                last_error = Some(err);
                continue;
            }
        };
        anyhow::ensure!(
            !rule.reserved_http_origin(target_addr),
            "unprotected route resolved to a reserved HTTP origin"
        );
        debug!("TCP connect {original_client} => {target_addr}");

        match connect_target(&target, target_addr, runtime.timeouts.connect, interactive).await {
            Ok(target_stream) => {
                let initial_payload = initial_payload.to_vec();
                let proxy_header = if rule.haproxy {
                    Some(build_proxy_v2_header(
                        original_client.ip(),
                        original_client.port(),
                        target_addr.ip(),
                        target_port,
                        false,
                    ))
                } else {
                    None
                };

                maybe_notify_connect(&runtime, &rule, &target, original_client).await;

                return copy_bidirectional(
                    client,
                    target_stream,
                    original_client,
                    target_addr,
                    target,
                    Arc::clone(&runtime),
                    forwarded_proto,
                    proxy_header,
                    initial_payload,
                    interactive,
                    if !rule.uses_raknet_udp() {
                        rule.nethernet_advertise_host
                            .zip(rule.nethernet_advertise_port.or(rule.udp))
                    } else {
                        None
                    },
                    rule.nethernet_diagnostics && !rule.uses_raknet_udp(),
                )
                .await;
            }
            Err(err) => {
                last_error = Some(err);
            }
        }
    }

    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("all TCP targets failed")))
}

async fn resolve_target_addr(host: &str, port: u16) -> Result<SocketAddr> {
    crate::dns_cache::resolve_first_cached(host, port).await
}

#[allow(clippy::too_many_arguments)]
async fn copy_bidirectional(
    client: ProxyStream,
    target: ProxyStream,
    client_addr: SocketAddr,
    target_addr: SocketAddr,
    target_config: ProxyTarget,
    runtime: Arc<AppRuntime>,
    forwarded_proto: &'static str,
    proxy_header: Option<Vec<u8>>,
    initial_client_payload: Vec<u8>,
    interactive: bool,
    advertise: Option<(std::net::IpAddr, u16)>,
    diagnostics: bool,
) -> Result<()> {
    let rewrite_signaling = advertise.is_some()
        && http_request_path(&initial_client_payload)
            .is_some_and(|p| p == "/v1/join" || p.starts_with("/v1/join/"));
    let signaling = rewrite_signaling || (diagnostics && target_config.url_protocol.is_none());
    let buf_size = if interactive && target_config.url_protocol.is_none() {
        GAME_RELAY_BUFFER_SIZE
    } else {
        HTTP_RELAY_BUFFER_SIZE
    };

    // Lock-free plain TCP fast path: uses `TcpStream::into_split()` (zero
    // Mutex contention, zero dynamic dispatch), coalesces PROXY v2 header +
    // initial payload into a single TCP segment, and re-arms Linux TCP_QUICKACK.
    // Runs both directions concurrently inside the connection task via `try_join!`
    // to avoid two extra `tokio::spawn` allocations and scheduler hops per connection.
    let (client, mut target) = match (client, target) {
        (ProxyStream::Plain(client_tcp), ProxyStream::Plain(target_tcp))
            if !signaling && target_config.url_protocol.is_none() =>
        {
            let (client_read, client_write) = client_tcp.into_split();
            let (target_read, target_write) = target_tcp.into_split();
            let (sent, recv) = tokio::try_join!(
                pump_tcp_fast(
                    client_read,
                    target_write,
                    proxy_header,
                    initial_client_payload,
                    runtime.metrics.clone(),
                    Direction::ClientToTarget,
                    buf_size,
                ),
                pump_tcp_fast(
                    target_read,
                    client_write,
                    None,
                    Vec::new(),
                    runtime.metrics.clone(),
                    Direction::TargetToClient,
                    buf_size,
                ),
            )?;
            debug!("TCP closed {client_addr} => {target_addr} sent={sent} recv={recv}");
            return Ok(());
        }
        other => other,
    };

    if let Some(header) = proxy_header {
        target.write_all(&header).await?;
        runtime.metrics.tcp_client_to_target_bytes(header.len());
    }

    let (client_read, client_write) = tokio::io::split(client.into_boxed());
    let (target_read, target_write) = tokio::io::split(target.into_boxed());
    let context = crate::nethernet_diagnostics::Context {
        client: client_addr,
        backend: target_addr,
    };
    let (client_to_target, target_to_client) = if signaling {
        if diagnostics {
            context.emit(
                "tcp_start",
                serde_json::json!({"advertise":advertise.map(|(ip,p)| format!("{ip}:{p}"))}),
            );
        }
        let c2t = if diagnostics {
            tokio::spawn(crate::nethernet_diagnostics::relay(
                client_read,
                target_write,
                initial_client_payload,
                false,
                context,
                runtime.metrics.clone(),
            ))
        } else {
            tokio::spawn(pump(
                client_read,
                target_write,
                initial_client_payload,
                runtime.metrics.clone(),
                Direction::ClientToTarget,
            ))
        };
        let t2c = if let Some(endpoint) = advertise.filter(|_| rewrite_signaling) {
            tokio::spawn(crate::nethernet_signaling::relay_answers(
                target_read,
                client_write,
                endpoint,
                runtime.metrics.clone(),
                diagnostics.then_some(context),
            ))
        } else {
            tokio::spawn(crate::nethernet_diagnostics::relay(
                target_read,
                client_write,
                Vec::new(),
                true,
                context,
                runtime.metrics.clone(),
            ))
        };
        (c2t, t2c)
    } else if target_config.url_protocol.is_none() {
        let c2t = tokio::spawn(pump(
            client_read,
            target_write,
            initial_client_payload,
            runtime.metrics.clone(),
            Direction::ClientToTarget,
        ));
        let t2c = tokio::spawn(pump(
            target_read,
            client_write,
            Vec::new(),
            runtime.metrics.clone(),
            Direction::TargetToClient,
        ));
        (c2t, t2c)
    } else {
        spawn_rewrite_relay(
            client_read,
            client_write,
            target_read,
            target_write,
            target_config,
            runtime.metrics.clone(),
            forwarded_proto,
            initial_client_payload,
            client_addr,
            target_addr,
        )
    };

    let result = run_relay(client_to_target, target_to_client).await;
    if signaling && diagnostics {
        context.emit("tcp_end",serde_json::json!({"success":result.is_ok(),"errorKind":if result.is_err() {"relay_error"} else {"none"}}));
    }
    let (sent, recv) = result?;
    debug!("TCP closed {client_addr} => {target_addr} sent={sent} recv={recv}");
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    ClientToTarget,
    TargetToClient,
}

fn record_bytes(metrics: &PerformanceMetrics, direction: Direction, bytes: usize) {
    match direction {
        Direction::ClientToTarget => metrics.tcp_client_to_target_bytes(bytes),
        Direction::TargetToClient => metrics.tcp_target_to_client_bytes(bytes),
    }
}

#[cfg(target_os = "linux")]
struct PipeGuard {
    read_fd: i32,
    write_fd: i32,
    dirty: bool,
}

#[cfg(target_os = "linux")]
impl PipeGuard {
    fn acquire(pipe_size: usize) -> io::Result<Self> {
        if let Some(pipe) = pipe_pool().lock().unwrap_or_else(|e| e.into_inner()).pop() {
            return Ok(pipe);
        }
        let mut fds = [0i32; 2];
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        let guard = Self {
            read_fd: fds[0],
            write_fd: fds[1],
            dirty: false,
        };
        let _ = unsafe { libc::fcntl(guard.write_fd, libc::F_SETPIPE_SZ, pipe_size as libc::c_int) };
        Ok(guard)
    }

    fn release(mut self) {
        if !self.dirty {
            let mut pool = pipe_pool().lock().unwrap_or_else(|e| e.into_inner());
            if pool.len() < 64 {
                pool.push(self);
                return;
            }
        }
        // Mark dirty so Drop closes the fds cleanly.
        self.dirty = true;
    }
}

#[cfg(target_os = "linux")]
fn pipe_pool() -> &'static StdMutex<Vec<PipeGuard>> {
    static POOL: OnceLock<StdMutex<Vec<PipeGuard>>> = OnceLock::new();
    POOL.get_or_init(|| StdMutex::new(Vec::with_capacity(64)))
}

#[cfg(target_os = "linux")]
impl Drop for PipeGuard {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

/// Zero-copy kernel-space TCP relay using Linux `splice(2)`.
/// Moves sk_buff page references between sockets without copying bytes into userspace.
#[cfg(target_os = "linux")]
async fn splice_loop(
    reader: &OwnedReadHalf,
    writer: &OwnedWriteHalf,
    metrics: &PerformanceMetrics,
    direction: Direction,
    buf_size: usize,
) -> io::Result<Option<u64>> {
    use std::os::fd::AsRawFd;
    use tokio::io::Interest;

    let mut pipe = match PipeGuard::acquire(HTTP_RELAY_BUFFER_SIZE) {
        Ok(p) => p,
        Err(_) => return Ok(None),
    };
    let reader_fd = reader.as_ref().as_raw_fd();
    let writer_fd = writer.as_ref().as_raw_fd();
    let flags = libc::SPLICE_F_MOVE | libc::SPLICE_F_NONBLOCK;
    let splice_chunk = HTTP_RELAY_BUFFER_SIZE;
    let adapt_client_link =
        direction == Direction::TargetToClient && buf_size == GAME_RELAY_BUFFER_SIZE;
    let mut link_state = AdaptiveLinkState::default();
    let mut last_link_check = Instant::now();
    let mut total = 0u64;

    loop {
        if adapt_client_link && last_link_check.elapsed() >= Duration::from_secs(2) {
            adapt_client_tcp_for_link_quality(writer_fd, &mut link_state);
            last_link_check = Instant::now();
        }
        let n = match reader.as_ref().try_io(Interest::READABLE, || {
            let rc = unsafe {
                libc::splice(
                    reader_fd,
                    std::ptr::null_mut(),
                    pipe.write_fd,
                    std::ptr::null_mut(),
                    splice_chunk,
                    flags,
                )
            };
            if rc < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(rc as usize)
            }
        }) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                reader.readable().await?;
                continue;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err)
                if matches!(
                    err.raw_os_error(),
                    Some(libc::EINVAL) | Some(libc::ENOSYS)
                ) && total == 0 =>
            {
                pipe.release();
                return Ok(None);
            }
            Err(err) => return Err(err),
        };

        if n < 4096 {
            rearm_tcp_quickack(reader_fd);
        }

        pipe.dirty = true;
        let mut remaining = n;
        while remaining > 0 {
            let written = match writer.as_ref().try_io(Interest::WRITABLE, || {
                let rc = unsafe {
                    libc::splice(
                        pipe.read_fd,
                        std::ptr::null_mut(),
                        writer_fd,
                        std::ptr::null_mut(),
                        remaining,
                        flags,
                    )
                };
                if rc < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(rc as usize)
                }
            }) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "zero-byte splice write to peer socket",
                    ));
                }
                Ok(w) => w,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    writer.writable().await?;
                    continue;
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            };

            remaining -= written;
            record_bytes(metrics, direction, written);
            total += written as u64;
        }
        pipe.dirty = false;
    }

    pipe.release();
    Ok(Some(total))
}

async fn pump_tcp_fast(
    mut reader: OwnedReadHalf,
    mut writer: OwnedWriteHalf,
    proxy_header: Option<Vec<u8>>,
    initial: Vec<u8>,
    metrics: PerformanceMetrics,
    direction: Direction,
    buf_size: usize,
) -> io::Result<u64> {
    #[cfg(target_os = "linux")]
    use std::os::fd::AsRawFd;

    let mut total = 0u64;

    match (proxy_header, initial.is_empty()) {
        (Some(mut hdr), false) => {
            hdr.extend_from_slice(&initial);
            writer.write_all(&hdr).await?;
            record_bytes(&metrics, direction, hdr.len());
            total += hdr.len() as u64;
        }
        (Some(hdr), true) => {
            writer.write_all(&hdr).await?;
            record_bytes(&metrics, direction, hdr.len());
            total += hdr.len() as u64;
        }
        (None, false) => {
            writer.write_all(&initial).await?;
            record_bytes(&metrics, direction, initial.len());
            total += initial.len() as u64;
        }
        (None, true) => {}
    }

    #[cfg(target_os = "linux")]
    {
        if let Some(spliced) = splice_loop(&reader, &writer, &metrics, direction, buf_size).await? {
            total += spliced;
            let _ = writer.shutdown().await;
            return Ok(total);
        }
    }

    let mut buf = vec![0u8; buf_size];
    loop {
        let len = reader.read(&mut buf).await?;
        if len == 0 {
            break;
        }
        #[cfg(target_os = "linux")]
        if buf_size == GAME_RELAY_BUFFER_SIZE || len < 4096 {
            rearm_tcp_quickack(reader.as_ref().as_raw_fd());
        }
        writer.write_all(&buf[..len]).await?;
        record_bytes(&metrics, direction, len);
        total += len as u64;
    }

    let _ = writer.shutdown().await;
    Ok(total)
}

async fn pump<R, W>(
    mut reader: R,
    mut writer: W,
    initial: Vec<u8>,
    metrics: PerformanceMetrics,
    direction: Direction,
) -> io::Result<u64>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut total = 0u64;

    if !initial.is_empty() {
        writer.write_all(&initial).await?;
        record_bytes(&metrics, direction, initial.len());
        total += initial.len() as u64;
    }

    let mut buf = vec![0u8; HTTP_RELAY_BUFFER_SIZE];
    loop {
        let len = reader.read(&mut buf).await?;
        if len == 0 {
            break;
        }
        writer.write_all(&buf[..len]).await?;
        record_bytes(&metrics, direction, len);
        total += len as u64;
    }

    let _ = writer.shutdown().await;
    Ok(total)
}

async fn run_relay(
    mut client_to_target: JoinHandle<io::Result<u64>>,
    mut target_to_client: JoinHandle<io::Result<u64>>,
) -> Result<(u64, u64)> {
    let mut sent = 0u64;
    let mut recv = 0u64;
    let mut c2t_done = false;
    let mut t2c_done = false;

    while !(c2t_done && t2c_done) {
        tokio::select! {
            result = &mut client_to_target, if !c2t_done => {
                c2t_done = true;
                match result {
                    Ok(Ok(bytes)) => sent = bytes,
                    Ok(Err(err)) => {
                        target_to_client.abort();
                        return Err(err.into());
                    }
                    Err(join_err) => {
                        target_to_client.abort();
                        return Err(anyhow::anyhow!("client->target relay task failed: {join_err}"));
                    }
                }
            }
            result = &mut target_to_client, if !t2c_done => {
                t2c_done = true;
                match result {
                    Ok(Ok(bytes)) => recv = bytes,
                    Ok(Err(err)) => {
                        client_to_target.abort();
                        return Err(err.into());
                    }
                    Err(join_err) => {
                        client_to_target.abort();
                        return Err(anyhow::anyhow!("target->client relay task failed: {join_err}"));
                    }
                }
            }
        }
    }

    Ok((sent, recv))
}

#[allow(clippy::too_many_arguments)]
fn spawn_rewrite_relay(
    mut client_read: ReadHalf<BoxedStream>,
    mut client_write: WriteHalf<BoxedStream>,
    mut target_read: ReadHalf<BoxedStream>,
    mut target_write: WriteHalf<BoxedStream>,
    target_config: ProxyTarget,
    metrics: PerformanceMetrics,
    forwarded_proto: &'static str,
    initial_client_payload: Vec<u8>,
    client_addr: SocketAddr,
    target_addr: SocketAddr,
) -> (JoinHandle<io::Result<u64>>, JoinHandle<io::Result<u64>>) {
    let request_target_config = target_config.clone();
    let response_target_config = target_config;
    let request_metrics = metrics.clone();
    let response_metrics = metrics;

    let client_to_target = tokio::spawn(async move {
        let mut total = 0u64;
        let mut buf = vec![0u8; HTTP_RELAY_BUFFER_SIZE];
        let mut awaiting_initial_http_header = request_target_config.url_protocol.is_some();
        let mut pending_initial_http = Vec::new();

        let mut handle_chunk = |chunk: &[u8]| {
            if awaiting_initial_http_header {
                pending_initial_http.extend_from_slice(chunk);
                if pending_initial_http
                    .windows(4)
                    .position(|window| window == b"\r\n\r\n")
                    .is_none()
                {
                    return None;
                }

                awaiting_initial_http_header = false;
                let merged = std::mem::take(&mut pending_initial_http);
                return Some(if is_likely_http_request(&merged) {
                    rewrite_http_request(&merged, &request_target_config, forwarded_proto)
                } else {
                    merged
                });
            }

            Some(
                if request_target_config.url_protocol.is_some() && is_likely_http_request(chunk) {
                    rewrite_http_request(chunk, &request_target_config, forwarded_proto)
                } else {
                    chunk.to_vec()
                },
            )
        };

        if let Some(outgoing) = handle_chunk(&initial_client_payload) {
            target_write.write_all(&outgoing).await?;
            request_metrics.tcp_client_to_target_bytes(outgoing.len());
            total += outgoing.len() as u64;
        }

        loop {
            let len = client_read.read(&mut buf).await?;
            if len == 0 {
                break;
            }

            if let Some(outgoing) = handle_chunk(&buf[..len]) {
                target_write.write_all(&outgoing).await?;
                request_metrics.tcp_client_to_target_bytes(outgoing.len());
                total += outgoing.len() as u64;
            }
        }

        if !pending_initial_http.is_empty() {
            if awaiting_initial_http_header {
                warn!(
                    "TCP request from {} to {} closed before complete initial HTTP headers were received",
                    client_addr, target_addr
                );
            }
            target_write.write_all(&pending_initial_http).await?;
            request_metrics.tcp_client_to_target_bytes(pending_initial_http.len());
            total += pending_initial_http.len() as u64;
        }

        let _ = target_write.shutdown().await;
        Ok::<u64, io::Error>(total)
    });

    let target_to_client = tokio::spawn(async move {
        let mut total = 0u64;
        let mut response_head_handled = response_target_config.url_protocol.is_none();
        let mut pending = Vec::new();
        let mut buf = vec![0u8; HTTP_RELAY_BUFFER_SIZE];

        loop {
            let len = target_read.read(&mut buf).await?;
            if len == 0 {
                break;
            }

            if response_head_handled {
                client_write.write_all(&buf[..len]).await?;
                response_metrics.tcp_target_to_client_bytes(len);
                total += len as u64;
                continue;
            }

            pending.extend_from_slice(&buf[..len]);
            if let Some(header_end) = pending.windows(4).position(|window| window == b"\r\n\r\n") {
                let _ = header_end;
                response_head_handled = true;
                let rewritten = rewrite_http_response(&pending, &response_target_config);
                client_write.write_all(&rewritten).await?;
                response_metrics.tcp_target_to_client_bytes(rewritten.len());
                total += rewritten.len() as u64;
                pending.clear();
            }
        }

        if !pending.is_empty() {
            client_write.write_all(&pending).await?;
            response_metrics.tcp_target_to_client_bytes(pending.len());
            total += pending.len() as u64;
        }

        let _ = client_write.shutdown().await;
        Ok::<u64, io::Error>(total)
    });

    (client_to_target, target_to_client)
}

fn cached_https_connector() -> Result<TlsConnector> {
    static CONNECTOR: OnceLock<Result<TlsConnector, String>> = OnceLock::new();
    match CONNECTOR.get_or_init(|| {
        let mut roots = RootCertStore::empty();
        let certs = rustls_native_certs::load_native_certs();
        for cert in certs.certs {
            roots.add(cert).map_err(|e| e.to_string())?;
        }
        let mut config = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(TlsConnector::from(Arc::new(config)))
    }) {
        Ok(connector) => Ok(connector.clone()),
        Err(msg) => Err(anyhow::anyhow!(
            "failed to initialize HTTPS TLS connector: {msg}"
        )),
    }
}

const WARM_POOL_TTL: Duration = Duration::from_secs(5);
const WARM_POOL_MAX_PER_ADDR: usize = 2;

/// Reactive upstream TCP pre-connect pool for interactive game backends.
/// Eliminates the 1-RTT backend TCP 3-way handshake on active player joins
/// without generating background traffic when the server is idle.
struct WarmTcpPoolState {
    idle: HashMap<SocketAddr, Vec<(TcpStream, Instant)>>,
    in_flight: HashMap<SocketAddr, usize>,
}

struct WarmTcpPool {
    state: StdMutex<WarmTcpPoolState>,
}

impl WarmTcpPool {
    fn global() -> &'static Self {
        static POOL: OnceLock<WarmTcpPool> = OnceLock::new();
        POOL.get_or_init(|| WarmTcpPool {
            state: StdMutex::new(WarmTcpPoolState {
                idle: HashMap::new(),
                in_flight: HashMap::new(),
            }),
        })
    }

    fn take(&self, addr: SocketAddr) -> Option<TcpStream> {
        let now = Instant::now();
        // Pop candidates under the lock, then probe/drop outside the lock so
        // recv(2)/close(2) syscalls never serialize other Tokio worker threads.
        loop {
            let candidate = {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let list = guard.idle.get_mut(&addr)?;
                list.pop()
            };
            let Some((stream, created_at)) = candidate else {
                return None;
            };
            if now.duration_since(created_at) >= WARM_POOL_TTL {
                drop(stream);
                continue;
            }
            let mut probe = [0u8; 1];
            match stream.try_read(&mut probe) {
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Some(stream),
                _ => {
                    drop(stream);
                    continue;
                }
            }
        }
    }

    fn put(&self, addr: SocketAddr, stream: TcpStream) {
        let now = Instant::now();
        let mut stale = Vec::new();
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let list = guard.idle.entry(addr).or_default();
            let mut i = 0;
            while i < list.len() {
                if now.duration_since(list[i].1) >= WARM_POOL_TTL {
                    stale.push(list.swap_remove(i).0);
                } else {
                    i += 1;
                }
            }
            if list.len() < WARM_POOL_MAX_PER_ADDR {
                list.push((stream, now));
            } else {
                stale.push(stream);
            }
        }
        drop(stale);
    }

    fn spawn_replenish(&self, addr: SocketAddr, connect_timeout: Duration, interactive: bool) {
        let mut stale = Vec::new();
        let should_spawn = {
            let now = Instant::now();
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let in_flight = guard.in_flight.get(&addr).copied().unwrap_or(0);
            let list = guard.idle.entry(addr).or_default();
            let mut i = 0;
            while i < list.len() {
                if now.duration_since(list[i].1) >= WARM_POOL_TTL {
                    stale.push(list.swap_remove(i).0);
                } else {
                    i += 1;
                }
            }
            if list.len() + in_flight < WARM_POOL_MAX_PER_ADDR {
                *guard.in_flight.entry(addr).or_insert(0) += 1;
                true
            } else {
                false
            }
        };
        drop(stale);
        if !should_spawn {
            return;
        }
        tokio::spawn(async move {
            let connected = timeout(connect_timeout, TcpStream::connect(addr)).await;
            {
                let mut guard = WarmTcpPool::global()
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(count) = guard.in_flight.get_mut(&addr) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        guard.in_flight.remove(&addr);
                    }
                }
            }
            if let Ok(Ok(tcp)) = connected {
                apply_tcp_low_latency(&tcp, interactive, "tcp target warm");
                WarmTcpPool::global().put(addr, tcp);
            }
        });
    }
}

async fn connect_target(
    target: &ProxyTarget,
    target_addr: SocketAddr,
    connect_timeout: Duration,
    interactive: bool,
) -> Result<ProxyStream> {
    let use_warm_pool =
        interactive && target.url_protocol.is_none() && !target_addr.ip().is_loopback();
    let tcp = if use_warm_pool {
        let pool = WarmTcpPool::global();
        let stream = match pool.take(target_addr) {
            Some(warm) => warm,
            None => {
                let fresh = timeout(connect_timeout, TcpStream::connect(target_addr)).await??;
                apply_tcp_low_latency(&fresh, interactive, "tcp target");
                fresh
            }
        };
        pool.spawn_replenish(target_addr, connect_timeout, interactive);
        stream
    } else {
        let fresh = timeout(connect_timeout, TcpStream::connect(target_addr)).await??;
        apply_tcp_low_latency(&fresh, interactive, "tcp target");
        fresh
    };

    if target.url_protocol.as_deref() == Some("https") {
        let connector = cached_https_connector()?;
        let server_name = ServerName::try_from(target.host.clone())?;
        let stream = connector.connect(server_name, tcp).await?;
        Ok(ProxyStream::Tls(Box::new(stream) as BoxedStream))
    } else {
        Ok(ProxyStream::Plain(tcp))
    }
}

async fn maybe_notify_connect(
    runtime: &AppRuntime,
    rule: &ListenerRule,
    target: &ProxyTarget,
    client_addr: SocketAddr,
) {
    runtime
        .connection_ip_mapper
        .register_connection(client_addr.ip().to_string(), "TCP")
        .await;
    let target_key = format!("{}:{}", target.host, target.tcp.unwrap_or_default());
    if runtime.use_rest_api {
        runtime
            .connection_buffer
            .add_pending(
                client_addr.ip().to_string(),
                client_addr.port(),
                "TCP",
                target_key,
            )
            .await;
    } else {
        let Some(webhook) = rule
            .webhook
            .as_deref()
            .filter(|webhook| !webhook.trim().is_empty())
        else {
            return;
        };
        runtime
            .notifier
            .add_connect_group(
                webhook.to_string(),
                target_key,
                client_addr.ip().to_string(),
                client_addr.port(),
                "TCP",
            )
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ddos_guard::DdosGuardSettings;
    use crate::runtime::{ip_tests, ConnectionIpMapper};

    #[tokio::test]
    async fn hostname_router_buffers_fragmented_headers_and_preserves_real_proxy_identity() {
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = backend.local_addr().unwrap().port();
        let rule: ListenerRule = serde_yaml::from_str(&format!("tcp: 443\nhaproxy: true\ntarget: {{host: 127.0.0.1, tcp: 1}}\nhttpMappings:\n  - {{hostname: share.pexserver.com, path: /, target: {{host: 127.0.0.1, tcp: {port}}}}}\n")).unwrap();
        let upstream = tokio::spawn(async move {
            let (mut stream, _) = backend.accept().await.unwrap();
            let mut proxy = [0; 28];
            stream.read_exact(&mut proxy).await.unwrap();
            assert_eq!(
                parse_proxy_chain(&proxy).unwrap().headers[0]
                    .source_address
                    .to_string(),
                "203.0.113.42"
            );
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
            }
            assert!(String::from_utf8_lossy(&request).contains("Host: share.pexserver.com"));
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK")
                .await
                .unwrap();
            stream.shutdown().await.unwrap();
        });
        let (mut client, proxy) = tokio::io::duplex(1024);
        let task = tokio::spawn(handle_client(
            ProxyStream::Tls(Box::new(proxy)),
            "203.0.113.42:1234".parse().unwrap(),
            Arc::new(rule.clone()),
            Arc::new(AppRuntime::new(
                false,
                false,
                vec![],
                DdosGuardSettings::default(),
            )),
        ));
        client.write_all(b"GET / HTTP/1.1\r\nHo").await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        client
            .write_all(b"st: share.pexserver.com\r\n\r\n")
            .await
            .unwrap();
        let mut reply = Vec::new();
        timeout(Duration::from_secs(2), client.read_to_end(&mut reply))
            .await
            .unwrap()
            .unwrap();
        assert!(reply.ends_with(b"OK"));
        client.shutdown().await.unwrap();
        task.await.unwrap().unwrap();
        upstream.await.unwrap();
        let (mut client, proxy) = tokio::io::duplex(1024);
        let task = tokio::spawn(handle_client(
            ProxyStream::Tls(Box::new(proxy)),
            "203.0.113.42:1234".parse().unwrap(),
            Arc::new(rule),
            Arc::new(AppRuntime::new(
                false,
                false,
                vec![],
                DdosGuardSettings::default(),
            )),
        ));
        let mut forged = build_proxy_v2_header(
            "1.2.3.4".parse().unwrap(),
            1234,
            "127.0.0.1".parse().unwrap(),
            443,
            false,
        );
        forged.extend_from_slice(b"GET / HTTP/1.1\r\nHost: share.pexserver.com\r\n\r\n");
        client.write_all(&forged).await.unwrap();
        assert!(timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .is_err());
    }

    #[tokio::test]
    async fn diagnostics_do_not_wait_for_http_headers_before_forwarding() {
        for (diagnostics, correction) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            for request in [
                b"\x16\x03\x01\0\x04abcd".as_slice(),
                b"GET /v1/join HTTP/1.1\nHost: example.com\n\n".as_slice(),
            ] {
                let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = backend.local_addr().unwrap().port();
                let expected = request.to_vec();
                let upstream = tokio::spawn(async move {
                    let (mut stream, _) = backend.accept().await.unwrap();
                    let mut received = vec![0; expected.len()];
                    stream.read_exact(&mut received).await.unwrap();
                    assert_eq!(received, expected);
                    stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nACK")
                        .await
                        .unwrap();
                    stream.shutdown().await.unwrap();
                });
                let rule: ListenerRule = serde_yaml::from_str(&format!("tcp: 19132\nudp: 19132\nbedrockTransport: nethernet\nnethernetDiagnostics: {diagnostics}\nnethernetAdvertiseHost: {}\ntarget:\n  host: 127.0.0.1\n  tcp: {port}\n  udp: 19132\n", if correction { "132.145.118.98" } else { "null" })).unwrap();
                let (mut client, proxy) = tokio::io::duplex(1024);
                let task = tokio::spawn(handle_client(
                    ProxyStream::Tls(Box::new(proxy)),
                    "203.0.113.42:1234".parse().unwrap(),
                    Arc::new(rule),
                    Arc::new(AppRuntime::new(
                        false,
                        false,
                        vec![],
                        DdosGuardSettings::default(),
                    )),
                ));
                client.write_all(request).await.unwrap();
                let mut reply = [0; 41];
                let result =
                    timeout(Duration::from_millis(500), client.read_exact(&mut reply)).await;
                if result.is_err() {
                    task.abort();
                    upstream.abort();
                }
                assert!(
                    result.is_ok(),
                    "diagnostics={diagnostics}, correction={correction} blocked the initial request"
                );
                assert_eq!(&reply, b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nACK");
                client.shutdown().await.unwrap();
                task.await.unwrap().unwrap();
                upstream.await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn nethernet_fragmented_request_preserves_proxy_ip_and_rewrites_answer() {
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = backend.local_addr().unwrap().port();
        let rule: ListenerRule = serde_yaml::from_str(&format!(
            "tcp: 19132\nudp: 19132\nhaproxy: true\nbedrockTransport: nethernet\nnethernetAdvertiseHost: 132.145.118.98\ntarget:\n  host: 127.0.0.1\n  tcp: {port}\n  udp: 5001\n"
        )).unwrap();
        let upstream = tokio::spawn(async move {
            let (mut stream, _) = backend.accept().await.unwrap();
            let mut proxy = [0; 28];
            stream.read_exact(&mut proxy).await.unwrap();
            let parsed = parse_proxy_chain(&proxy).unwrap();
            assert_eq!(parsed.headers[0].source_address.to_string(), "203.0.113.42");
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
            }
            assert!(request.starts_with(b"POST /v1/join/123 HTTP/1.1"));
            let body = "v=0\r\nm=application 5001 UDP/DTLS/SCTP webrtc-datachannel\r\na=fingerprint:sha-256 KEEP\r\na=candidate:1 1 UDP 2114977535 127.0.0.1 5001 typ host\r\n";
            let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{body}",body.len());
            for chunk in response.as_bytes().chunks(11) {
                stream.write_all(chunk).await.unwrap();
            }
            stream.shutdown().await.unwrap();
        });
        let (mut client, proxy) = tokio::io::duplex(64);
        let runtime = Arc::new(AppRuntime::new(
            false,
            false,
            vec![],
            DdosGuardSettings::default(),
        ));
        let task = tokio::spawn(handle_client(
            ProxyStream::Tls(Box::new(proxy)),
            "203.0.113.42:45678".parse().unwrap(),
            Arc::new(rule),
            runtime,
        ));
        let result = timeout(Duration::from_secs(5), async {
            for chunk in b"POST /v1/join/123 HTTP/1.1\r\nHost: play.pexserver.com\r\nContent-Length: 0\r\n\r\n".chunks(3) {
                client.write_all(chunk).await.unwrap();
                tokio::task::yield_now().await;
            }
            client.shutdown().await.unwrap();
            let mut bytes = Vec::new(); client.read_to_end(&mut bytes).await.unwrap(); bytes
        }).await.unwrap();
        let result = String::from_utf8(result).unwrap();
        assert!(result.contains("132.145.118.98 19132 typ srflx raddr 127.0.0.1 rport 5001"));
        assert!(result.contains("a=fingerprint:sha-256 KEEP"));
        upstream.await.unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn records_connections_without_webhook_or_login_callback() {
        for use_rest_api in [false, true] {
            let directory = ip_tests::temporary_directory();
            let path = directory.join("connectionIP.json");
            let mut runtime =
                AppRuntime::new(use_rest_api, false, vec![], DdosGuardSettings::default());
            runtime.connection_ip_mapper = ConnectionIpMapper::new(path.clone(), true);
            let rule: ListenerRule = serde_yaml::from_str(
                "bind: 127.0.0.1\ntcp: 5000\ntarget:\n  host: 127.0.0.1\n  tcp: 5001\n",
            )
            .unwrap();
            let target = rule.targets_for(Protocol::Tcp)[0].clone();
            let peer = "203.0.113.1:12345".parse().unwrap();
            maybe_notify_connect(&runtime, &rule, &target, peer).await;
            runtime.connection_ip_mapper.flush().await;
            let records = ip_tests::read_connections(&path);
            assert_eq!(records[0].ip, "203.0.113.1");
            assert_eq!(records[0].protocol, "TCP");
            assert_eq!(records[0].connections, 1);
            let matched = runtime
                .connection_buffer
                .process_for_timestamp(crate::runtime::now_ms())
                .await;
            assert_eq!(matched.len(), usize::from(use_rest_api));
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[tokio::test]
    async fn plain_tcp_fast_path_coalesces_proxy_v2_and_relays_bidirectionally() {
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend.local_addr().unwrap().port();
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();

        let rule: ListenerRule = serde_yaml::from_str(&format!(
            "bind: 127.0.0.1\ntcp: {}\nhaproxy: true\ntarget:\n  host: 127.0.0.1\n  tcp: {}\n",
            proxy_addr.port(),
            backend_port
        ))
        .unwrap();
        let runtime = Arc::new(AppRuntime::new(
            false,
            false,
            vec![],
            DdosGuardSettings::default(),
        ));

        let upstream = tokio::spawn(async move {
            let (mut stream, _) = backend.accept().await.unwrap();
            let mut buf = vec![0u8; 256];
            let n = stream.read(&mut buf).await.unwrap();
            let parsed = parse_proxy_chain(&buf[..n]).unwrap();
            assert_eq!(parsed.headers.len(), 1);
            assert_eq!(&buf[parsed.payload_offset..n], b"mc-handshake");
            stream.write_all(b"mc-status-ok").await.unwrap();
            stream.shutdown().await.unwrap();
        });

        let relay = tokio::spawn(async move {
            let (stream, peer) = proxy_listener.accept().await.unwrap();
            handle_client(ProxyStream::Plain(stream), peer, Arc::new(rule), runtime)
                .await
                .unwrap();
        });

        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        client.write_all(b"mc-handshake").await.unwrap();
        client.shutdown().await.unwrap();
        let mut resp = Vec::new();
        client.read_to_end(&mut resp).await.unwrap();
        assert_eq!(resp, b"mc-status-ok");

        upstream.await.unwrap();
        relay.await.unwrap();
    }

    #[tokio::test]
    async fn splice_fast_path_streams_large_payload_and_warm_pool_reuses_live_socket() {
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_addr = backend.local_addr().unwrap();
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();

        let rule: ListenerRule = serde_yaml::from_str(&format!(
            "bind: 127.0.0.1\ntcp: {}\ntarget:\n  host: 127.0.0.1\n  tcp: {}\n",
            proxy_addr.port(),
            backend_addr.port()
        ))
        .unwrap();
        let runtime = Arc::new(AppRuntime::new(
            false,
            false,
            vec![],
            DdosGuardSettings::default(),
        ));

        let payload: Vec<u8> = (0..(512 * 1024)).map(|i| (i % 251) as u8).collect();
        let expected_len = payload.len();

        let upstream = tokio::spawn(async move {
            let (mut stream, _) = backend.accept().await.unwrap();
            let mut received = Vec::with_capacity(expected_len);
            stream.read_to_end(&mut received).await.unwrap();
            assert_eq!(received.len(), expected_len);
            stream.write_all(&received).await.unwrap();
            stream.shutdown().await.unwrap();
        });

        let relay = tokio::spawn(async move {
            let (stream, peer) = proxy_listener.accept().await.unwrap();
            handle_client(ProxyStream::Plain(stream), peer, Arc::new(rule), runtime)
                .await
                .unwrap();
        });

        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        client.write_all(&payload).await.unwrap();
        client.shutdown().await.unwrap();
        let mut echoed = Vec::with_capacity(expected_len);
        client.read_to_end(&mut echoed).await.unwrap();
        assert_eq!(echoed, payload);

        upstream.await.unwrap();
        relay.await.unwrap();

        // Verify WarmTcpPool hands back a live socket and discards a closed one.
        let pool_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let pool_addr = pool_listener.local_addr().unwrap();
        let pool = WarmTcpPool {
            state: StdMutex::new(WarmTcpPoolState {
                idle: HashMap::new(),
                in_flight: HashMap::new(),
            }),
        };
        let accept_task = tokio::spawn(async move {
            let (s1, _) = pool_listener.accept().await.unwrap();
            let (s2, _) = pool_listener.accept().await.unwrap();
            drop(s2); // close second socket immediately
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(s1);
        });
        let c1 = TcpStream::connect(pool_addr).await.unwrap();
        let c2 = TcpStream::connect(pool_addr).await.unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
        pool.put(pool_addr, c1);
        pool.put(pool_addr, c2); // LIFO: c2 is closed, should be skipped, c1 returned
        let taken = pool.take(pool_addr);
        assert!(taken.is_some());
        assert!(pool.take(pool_addr).is_none());
        accept_task.await.unwrap();
    }
}
