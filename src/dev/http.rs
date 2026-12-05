//! HTTP plumbing of `opngw dev`: a server loop, passing a request to a local upstream (with
//! WebSocket upgrades) and small answers.

use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::{CONNECTION, CONTENT_TYPE, HOST, UPGRADE};
use http::{HeaderMap, HeaderValue, Request, Response, StatusCode};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};

pub(crate) type BoxError = Box<dyn std::error::Error + Send + Sync>;
pub(crate) type Body = BoxBody<Bytes, BoxError>;

const CONNECT: Duration = Duration::from_secs(5);

/// Lowercase hex.
pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

pub(crate) fn full(bytes: impl Into<Bytes>) -> Body {
    Full::new(bytes.into()).map_err(|e| match e {}).boxed()
}

pub(crate) fn empty() -> Body {
    Empty::<Bytes>::new().map_err(|e| match e {}).boxed()
}

pub(crate) fn incoming(body: Incoming) -> Body {
    body.map_err(BoxError::from).boxed()
}

/// A response with a body; a builder error becomes a plain 500.
pub(crate) fn respond(
    status: StatusCode,
    content_type: &str,
    body: impl Into<Bytes>,
) -> Response<Body> {
    let mut response = Response::new(full(body));
    *response.status_mut() = status;
    if let Ok(value) = HeaderValue::from_str(content_type) {
        response.headers_mut().insert(CONTENT_TYPE, value);
    }
    response
}

pub(crate) fn json_response(status: StatusCode, value: &Value) -> Response<Body> {
    respond(status, "application/json", value.to_string())
}

/// An error of the bindings RPC (`{"error", "message"}`).
pub(crate) fn failure(status: u16, code: &str, message: &str) -> Response<Body> {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut response = json_response(status, &json!({ "error": code, "message": message }));
    if let Ok(value) = HeaderValue::from_str(code) {
        response.headers_mut().insert("x-opngw-error", value);
    }
    response
}

/// Reads a whole body (at most `limit` bytes).
pub(crate) async fn read<B>(mut body: B, limit: usize) -> Result<Bytes, String>
where
    B: hyper::body::Body<Data = Bytes> + Unpin,
    B::Error: std::fmt::Display,
{
    let mut out = bytes::BytesMut::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| e.to_string())?;
        if let Ok(data) = frame.into_data() {
            if out.len() + data.len() > limit {
                return Err(format!("the body is larger than {limit} bytes"));
            }
            out.extend_from_slice(&data);
        }
    }
    Ok(out.freeze())
}

/// Serves `listener` until the process ends; `handler` answers every request (HTTP/1.1 with
/// upgrades, or HTTP/2 with prior knowledge).
pub(crate) fn serve<F, Fut>(listener: TcpListener, handler: F) -> tokio::task::JoinHandle<()>
where
    F: Fn(Request<Incoming>, SocketAddr) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response<Body>> + Send + 'static,
{
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        loop {
            let Ok((stream, peer)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            };
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |request| {
                    let handler = Arc::clone(&handler);
                    async move { Ok::<_, Infallible>(handler(request, peer).await) }
                });
                let _ = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                    .serve_connection_with_upgrades(TokioIo::new(stream), service)
                    .await;
            });
        }
    })
}

pub(crate) fn is_upgrade(headers: &HeaderMap) -> bool {
    headers.contains_key(UPGRADE)
        && headers
            .get(CONNECTION)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.to_ascii_lowercase().contains("upgrade"))
}

/// Hop-by-hop headers a proxy does not pass on (the upgrade's own are kept for upgrades).
fn strip_hop(headers: &mut HeaderMap, upgrade: bool) {
    for name in [
        "keep-alive",
        "te",
        "trailer",
        "proxy-connection",
        "transfer-encoding",
    ] {
        headers.remove(name);
    }
    if !upgrade {
        headers.remove(CONNECTION);
        headers.remove(UPGRADE);
    }
}

/// Sends `request` to `addr` (its URI's path and query are kept, its `Host` too) and returns the
/// answer; a WebSocket upgrade is joined when the upstream accepts it.
pub(crate) async fn forward(
    mut request: Request<Body>,
    addr: SocketAddr,
    client_upgrade: Option<hyper::upgrade::OnUpgrade>,
) -> Result<Response<Body>, String> {
    let upgrade = client_upgrade.is_some();
    let path = request
        .uri()
        .path_and_query()
        .map_or("/", http::uri::PathAndQuery::as_str)
        .to_owned();
    *request.uri_mut() = path.parse().map_err(|_| "invalid path".to_owned())?;
    *request.version_mut() = http::Version::HTTP_11;
    if !request.headers().contains_key(HOST)
        && let Ok(value) = HeaderValue::from_str(&addr.to_string())
    {
        request.headers_mut().insert(HOST, value);
    }
    strip_hop(request.headers_mut(), upgrade);
    let stream = tokio::time::timeout(CONNECT, TcpStream::connect(addr))
        .await
        .map_err(|_| format!("{addr} did not accept the connection"))?
        .map_err(|e| format!("{addr}: {e}"))?;
    let _ = stream.set_nodelay(true);
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|e| e.to_string())?;
    tokio::spawn(async move {
        let _ = connection.with_upgrades().await;
    });
    let mut response = sender
        .send_request(request)
        .await
        .map_err(|e| format!("{addr}: {e}"))?;
    if response.status() == StatusCode::SWITCHING_PROTOCOLS
        && let Some(client) = client_upgrade
    {
        let upstream = hyper::upgrade::on(&mut response);
        tokio::spawn(async move {
            if let (Ok(client), Ok(upstream)) = (client.await, upstream.await) {
                let mut client = TokioIo::new(client);
                let mut upstream = TokioIo::new(upstream);
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            }
        });
        let (parts, _) = response.into_parts();
        return Ok(Response::from_parts(parts, empty()));
    }
    let (mut parts, body) = response.into_parts();
    strip_hop(&mut parts.headers, false);
    Ok(Response::from_parts(parts, incoming(body)))
}

/// Whether something accepts connections at `addr`.
pub(crate) async fn listening(addr: SocketAddr) -> bool {
    tokio::time::timeout(Duration::from_millis(500), TcpStream::connect(addr))
        .await
        .is_ok_and(|r| r.is_ok())
}

/// A free loopback port (bound and released: another process may take it meanwhile).
pub(crate) fn free_port() -> Result<u16, std::io::Error> {
    std::net::TcpListener::bind(("127.0.0.1", 0))?
        .local_addr()
        .map(|a| a.port())
}

/// `port` when it is free on loopback, else a free one.
pub(crate) fn port_or_free(port: Option<u16>) -> Result<(u16, bool), std::io::Error> {
    if let Some(port) = port
        && std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
    {
        return Ok((port, true));
    }
    Ok((free_port()?, false))
}
