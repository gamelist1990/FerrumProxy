//! Request-framed HTTP/1.1 for mappings which opted into peer identity.
//! The legacy unframed relay must never handle any bytes from these sessions.
use super::{connect_target, maybe_notify_connect, AppRuntime, BoxedStream, ListenerRule};
use crate::config::HttpTargetMapping;
use crate::forwarded::{
    mapping_proxy_header, overwrite_identity, strip_hop_headers, strip_identity,
    wait_while_upload_active,
};
use crate::http_rewrite::normalize_http_authority;
use crate::runtime::PerformanceMetrics;
use anyhow::{ensure, Context, Result};
use bytes::Bytes;
use http::{header, HeaderValue, Method, Request, Response, StatusCode, Version};
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Empty};
use hyper::{body::Incoming, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::sync::Arc;
use std::{io, net::SocketAddr, pin::Pin, task::Poll, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::{Notify, OnceCell};

type Reply = Response<UnsyncBoxBody<Bytes, hyper::Error>>;

pub(super) async fn serve(
    client: BoxedStream,
    first: Vec<u8>,
    peer: SocketAddr,
    rule: &ListenerRule,
    mapping: &HttpTargetMapping,
    runtime: &AppRuntime,
) -> Result<()> {
    // Replay all bytes consumed by the host selector, including any body or
    // already-pipelined requests. Hyper, not a delimiter scanner, frames them.
    let (reader, writer) = tokio::io::split(client);
    let replay = tokio::io::join(
        io::Cursor::new(first.into_boxed_slice()).chain(reader),
        writer,
    );
    let notified = OnceCell::new();
    let service = service_fn(|req| async {
        let reply = forward(req, peer, rule, mapping, runtime, &notified)
            .await
            .unwrap_or_else(|_| rejected(StatusCode::BAD_GATEWAY));
        Ok::<_, std::convert::Infallible>(reply)
    });
    hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(runtime.timeouts.initial_client_data)
        .max_buf_size(32768)
        .half_close(true)
        .serve_connection(TokioIo::new(replay), service)
        .await?;
    Ok(())
}

fn rejected(status: StatusCode) -> Reply {
    let mut response = Response::new(
        Empty::<Bytes>::new()
            .map_err(|never| match never {})
            .boxed_unsync(),
    );
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    response
}

fn validate_request(
    req: &Request<Incoming>,
    rule: &ListenerRule,
    mapping: &HttpTargetMapping,
) -> Result<()> {
    let headers = req.headers();
    ensure!(
        req.version() == Version::HTTP_11
            && req.method() != Method::CONNECT
            && !headers.contains_key(header::UPGRADE),
        "unsupported HTTP upgrade or version"
    );
    // Reject nomination of security-sensitive end-to-end headers as hop-by-hop.
    for value in headers.get_all(header::CONNECTION) {
        ensure!(
            value.to_str()?.split(',').all(|token| matches!(
                token.trim().to_ascii_lowercase().as_str(),
                "close" | "keep-alive" | "te" | "x-forwarded-for" | "forwarded" | "x-real-ip"
            )),
            "unsupported Connection option"
        );
    }
    if headers.contains_key(header::TRANSFER_ENCODING) {
        ensure!(
            headers.get_all(header::TRANSFER_ENCODING).iter().count() == 1
                && headers[header::TRANSFER_ENCODING]
                    .to_str()?
                    .eq_ignore_ascii_case("chunked")
                && !headers.contains_key(header::CONTENT_LENGTH),
            "ambiguous message framing"
        );
    }
    ensure!(
        headers.get_all(header::HOST).iter().count() == 1,
        "one Host required"
    );
    let host = normalize_http_authority(headers[header::HOST].to_str()?)?;
    let uri = req.uri();
    if let Some(authority) = uri.authority() {
        ensure!(
            normalize_http_authority(authority.as_str())? == host,
            "authority mismatch"
        );
    }
    ensure!(
        uri.path().starts_with('/')
            && rule
                .http_mapping_for_request(Some(uri.path()), Some(&host))
                .is_some_and(|selected| std::ptr::eq(selected, mapping)),
        "HTTP/1 route changed"
    );
    Ok(())
}

async fn forward(
    mut request: Request<Incoming>,
    peer: SocketAddr,
    rule: &ListenerRule,
    mapping: &HttpTargetMapping,
    runtime: &AppRuntime,
    notified: &OnceCell<()>,
) -> Result<Reply> {
    if validate_request(&request, rule, mapping).is_err() {
        return Ok(rejected(StatusCode::MISDIRECTED_REQUEST));
    }
    let path = request
        .uri()
        .path_and_query()
        .context("missing request path")?
        .clone();
    *request.uri_mut() = http::Uri::builder().path_and_query(path).build()?;
    let headers = request.headers_mut();
    let chunked = headers.contains_key(header::TRANSFER_ENCODING);
    strip_hop_headers(headers);
    if mapping.send_proxy_v2 {
        strip_identity(headers);
    } else {
        overwrite_identity(headers, peer)?;
    }
    // Never multiplex across the trust boundary. Let Hyper re-frame decoded
    // data; do not allow user-supplied identity in a trailing header block.
    headers.insert(header::CONNECTION, HeaderValue::from_static("close"));
    if chunked {
        headers.insert(
            header::TRANSFER_ENCODING,
            HeaderValue::from_static("chunked"),
        );
    }
    let request = request.map(|body| {
        body.map_frame(|mut frame| {
            if let Some(trailers) = frame.trailers_mut() {
                trailers.clear();
            }
            frame
        })
    });
    // Each request gets a fresh origin socket. Only retry connect failures,
    // never a request that might have reached an origin.
    for target in mapping.origins() {
        let addr = SocketAddr::new(target.host.parse()?, target.tcp.context("origin TCP")?);
        let Ok(socket) = connect_target(target, addr, runtime.timeouts.connect, false).await else {
            continue;
        };
        notified
            .get_or_init(|| maybe_notify_connect(runtime, rule, target, peer))
            .await;
        let activity = Arc::new(Notify::new());
        let mut io = OriginIo {
            activity: activity.clone(),
            socket: socket.into_boxed(),
            metrics: runtime.metrics.clone(),
        };
        if mapping.send_proxy_v2 {
            let prefix = mapping_proxy_header(peer, addr)?;
            tokio::time::timeout(runtime.timeouts.connect, io.write_all(&prefix)).await??;
        }
        let (mut client, connection) =
            hyper::client::conn::http1::handshake(TokioIo::new(io)).await?;
        let mut pump = tokio::task::JoinSet::new();
        pump.spawn(connection);
        let response = wait_while_upload_active(
            client.send_request(request),
            &activity,
            Duration::from_secs(90),
        )
        .await??;
        ensure!(
            response.status() != StatusCode::SWITCHING_PROTOCOLS,
            "unexpected origin upgrade"
        );
        let (mut parts, body) = response.into_parts();
        strip_hop_headers(&mut parts.headers);
        // Keep driving the origin only while the response is being consumed.
        let body = body
            .map_frame(move |frame| {
                let _ = &pump;
                frame
            })
            .boxed_unsync();
        return Ok(Response::from_parts(parts, body));
    }
    Ok(rejected(StatusCode::BAD_GATEWAY))
}

// Count actual wire bytes including rewritten headers, not just body frames.
struct OriginIo {
    activity: Arc<Notify>,
    socket: BoxedStream,
    metrics: PerformanceMetrics,
}
impl AsyncRead for OriginIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.socket).poll_read(cx, buf);
        self.metrics
            .tcp_target_to_client_bytes(buf.filled().len() - before);
        result
    }
}
impl AsyncWrite for OriginIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.socket).poll_write(cx, data);
        if let Poll::Ready(Ok(n)) = result {
            if n != 0 {
                self.activity.notify_one();
                self.metrics.tcp_client_to_target_bytes(n);
            }
        }
        result
    }
    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_flush(cx)
    }
    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ddos_guard::DdosGuardSettings;
    use crate::tcp::handle_client;
    use http_body_util::Full;
    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::timeout;

    #[tokio::test]
    async fn every_http1_message_is_framed_and_verified_before_forwarding() -> Result<()> {
        let origin = TcpListener::bind("127.0.0.1:0").await?;
        let proxy = TcpListener::bind("127.0.0.1:0").await?;
        let origin_port = origin.local_addr()?.port();
        let rule: ListenerRule = serde_yaml::from_str(&format!(
            "tcp: 443
httpMappings:
  - hostname: site.example
    path: /
    overwriteXForwardedFor: true
    target: {{host: 127.0.0.1, tcp: {origin_port}}}
  - hostname: site.example
    path: /docs
    target: {{host: 127.0.0.1, tcp: 9002}}
"
        ))?;
        let mut client = TcpStream::connect(proxy.local_addr()?).await?;
        let (socket, peer) = proxy.accept().await?;
        let runtime = Arc::new(AppRuntime::new(
            false,
            false,
            vec![],
            DdosGuardSettings::default(),
        ));
        let relay = tokio::spawn(handle_client(
            super::super::ProxyStream::Plain(socket),
            peer,
            Arc::new(rule),
            runtime.clone(),
        ));
        let upstream = tokio::spawn(async move {
            for (path, expected) in [
                ("/first", ""),
                ("/form?q=1", "hello"),
                ("/chunked", "world"),
            ] {
                let (stream, _) = origin.accept().await.unwrap();
                let service = service_fn(move |req: Request<Incoming>| async move {
                    assert_eq!(req.uri().to_string(), path);
                    let h = req.headers();
                    assert_eq!(h.get_all("x-forwarded-for").iter().count(), 1);
                    assert_eq!(h["x-forwarded-for"], "127.0.0.1");
                    assert_eq!(h[header::HOST], "site.example");
                    assert!(!h.contains_key("x-real-ip"));
                    assert!(!h.contains_key("forwarded"));
                    assert!(!h.contains_key("trailer"));
                    if path.starts_with("/form") {
                        assert_eq!(h[header::CONTENT_LENGTH], "5");
                        assert_eq!(h[header::ORIGIN], "https://site.example");
                        assert_eq!(h[header::REFERER], "https://site.example/form");
                    }
                    let data = req.into_body().collect().await.unwrap();
                    assert!(data.trailers().is_none_or(|h| h.is_empty()));
                    assert_eq!(data.to_bytes(), expected);
                    Ok::<_, std::convert::Infallible>(Response::new(Full::new(Bytes::from_static(
                        b"ok",
                    ))))
                });
                hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await
                    .unwrap();
            }
        });
        // Same socket, pipelined body boundaries, then a different route.
        client.write_all(concat!(
            "GET /first HTTP/1.1\r\nHost: site.example\r\n\r\n",
            "POST /form?q=1 HTTP/1.1\r\nHost: site.example\r\nContent-Length: 5\r\n",
            "X-Forwarded-For: 192.0.2.1\r\nx-FORWARDED-for: 192.0.2.2, 192.0.2.3\r\n",
            "Forwarded: for=192.0.2.1\r\nX-Real-IP: 192.0.2.1\r\n",
            "Origin: https://site.example\r\nReferer: https://site.example/form\r\n\r\nhello",
            "POST /chunked HTTP/1.1\r\nHost: site.example\r\nTransfer-Encoding: chunked\r\n",
            "Trailer: X-Forwarded-For\r\n\r\n2\r\nwo\r\n3\r\nrld\r\n0\r\nX-Forwarded-For: 192.0.2.4\r\n\r\n",
            "GET /docs HTTP/1.1\r\nHost: site.example\r\n\r\n"
        ).as_bytes()).await?;
        let mut replies = String::new();
        timeout(Duration::from_secs(5), client.read_to_string(&mut replies)).await??;
        assert_eq!(replies.matches("HTTP/1.1 200").count(), 3, "{replies}");
        assert_eq!(replies.matches("HTTP/1.1 421").count(), 1, "{replies}");
        timeout(Duration::from_secs(2), relay).await???;
        timeout(Duration::from_secs(2), upstream).await??;
        let metrics = runtime.metrics.snapshot();
        assert!(metrics.tcp.bytes_client_to_target > 10 && metrics.tcp.bytes_target_to_client > 6);
        Ok(())
    }

    #[tokio::test]
    async fn mixed_proxy_v2_and_xff_routes_separate_clients_and_reject_unmapped_requests(
    ) -> Result<()> {
        let origin = TcpListener::bind("127.0.0.1:0").await?;
        let plain = TcpListener::bind("127.0.0.1:0").await?;
        let fallback = TcpListener::bind("127.0.0.1:0").await?;
        let proxy = TcpListener::bind("127.0.0.1:0").await?;
        let rule: ListenerRule = serde_yaml::from_str(&format!(
            "tcp: 443
target: {{host: 127.0.0.1, tcp: {catch_all}}}
httpMappings:
  - {{hostname: site.example, path: /, sendProxyV2: true, target: {{host: 127.0.0.1, tcp: {v2}}}}}
  - {{hostname: blog.example, path: /, overwriteXForwardedFor: true, target: {{host: 127.0.0.1, tcp: {xff}}}}}
  - {{hostname: api.example, path: /v1, overwriteXForwardedFor: true, target: {{host: 127.0.0.1, tcp: {xff}}}}}
  - {{hostname: api-root.example, path: /, overwriteXForwardedFor: true, target: {{host: 127.0.0.1, tcp: {xff}}}}}
  - {{path: /, target: {{host: 127.0.0.1, tcp: {catch_all}}}}}
",
            v2 = origin.local_addr()?.port(), xff = plain.local_addr()?.port(),
            catch_all = fallback.local_addr()?.port(),
        ))?;
        let rule = Arc::new(rule);
        let runtime = Arc::new(AppRuntime::new(
            false,
            false,
            vec![],
            DdosGuardSettings::default(),
        ));
        let run = async {
            for (host, path, source, mode) in [
                ("site.example", "/api/health", "127.0.0.2", "v2"),
                ("site.example", "/api/health", "127.0.0.3", "v2"),
                ("blog.example", "/", "127.0.0.2", "xff"),
                ("api.example", "/v1", "127.0.0.3", "xff"),
                ("api.example", "/", "127.0.0.2", "reject"),
                ("api-root.example", "/", "127.0.0.3", "xff"),
                ("unknown.example", "/", "127.0.0.3", "reject"),
            ] {
                let socket = tokio::net::TcpSocket::new_v4()?;
                // Linux maps the whole 127/8 to loopback. Other platforms
                // need not have the aliases configured; still check peer ports.
                if cfg!(target_os = "linux") {
                    socket.bind(SocketAddr::new(source.parse()?, 0))?;
                }
                let mut client = socket.connect(proxy.local_addr()?).await?;
                let (stream, peer) = proxy.accept().await?;
                assert_eq!(peer, client.local_addr()?);
                let task = tokio::spawn(handle_client(
                    super::super::ProxyStream::Plain(stream),
                    peer,
                    rule.clone(),
                    runtime.clone(),
                ));
                let message = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nX-Forwarded-For: 192.0.2.1\r\nForwarded: for=192.0.2.2\r\nX-Real-IP: 192.0.2.3\r\nConnection: close\r\n\r\n");
                client.write_all(message.as_bytes()).await?;
                if mode != "reject" {
                    let endpoint = if mode == "v2" { &origin } else { &plain };
                    let (mut socket, _) = endpoint.accept().await?;
                    if mode == "v2" {
                        let mut prefix = [0; 28];
                        socket.read_exact(&mut prefix).await?;
                        let parsed = crate::proxy_protocol::parse_proxy_chain(&prefix)?;
                        assert_eq!(parsed.headers.len(), 1);
                        assert_eq!(parsed.headers[0].source_address, peer.ip());
                        assert_eq!(parsed.headers[0].source_port, peer.port());
                        assert_eq!(
                            parsed.headers[0].destination_port,
                            endpoint.local_addr()?.port()
                        );
                    }
                    let mut raw = Vec::new();
                    while !raw.ends_with(b"\r\n\r\n") {
                        raw.push(socket.read_u8().await?);
                        assert!(raw.len() < 4096);
                    }
                    let request = String::from_utf8(raw)?.to_ascii_lowercase();
                    assert!(request.starts_with(&format!("get {path} http/1.1\r\n")));
                    assert!(request.contains(&format!("\r\nhost: {host}\r\n")));
                    assert!(!request.contains("192.0.2."));
                    if mode == "xff" {
                        assert!(
                            request.contains(&format!("\r\nx-forwarded-for: {}\r\n", peer.ip()))
                        );
                    } else {
                        assert!(!request.contains("x-forwarded-for:"));
                    }
                    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}").await?;
                    socket.shutdown().await?;
                }
                let mut reply = String::new();
                client.read_to_string(&mut reply).await?;
                if mode == "reject" {
                    assert!(reply.starts_with("HTTP/1.1 421"), "{reply}");
                } else {
                    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
                    assert!(reply.ends_with("{\"ok\":true}"), "{reply}");
                }
                task.await??;
            }
            assert!(timeout(Duration::from_millis(50), fallback.accept())
                .await
                .is_err());
            Ok::<_, anyhow::Error>(())
        };
        timeout(Duration::from_secs(8), run).await??;
        Ok(())
    }
}
