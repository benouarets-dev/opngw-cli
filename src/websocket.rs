//! A small RFC 6455 WebSocket client (text frames, pings answered, close codes) on the management
//! client's HTTP stack, so `wss://` trusts the same roots and `--ca-file` as the API. It serves
//! `opngw db changes listen` (opngw ADR-0170 §1); binary frames are not spoken.

use std::time::Duration;

use base64::Engine as _;
use http::{Request, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use ring::rand::SecureRandom;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::{Client, Error};

const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// Largest message accepted from the server.
const MAX_MESSAGE: u64 = 16 << 20;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

const CONTINUATION: u8 = 0x0;
const TEXT: u8 = 0x1;
const BINARY: u8 = 0x2;
const CLOSE: u8 = 0x8;
const PING: u8 = 0x9;
const PONG: u8 = 0xA;

/// What the server sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Incoming {
    /// A text message.
    Text(String),
    /// The socket closed: the close code (1005 without one, 1006 when the connection broke)
    /// and reason. Nothing follows.
    Closed(u16, String),
}

enum Out {
    Frame(u8, Vec<u8>),
    Close(u16, String),
}

/// An open WebSocket: messages arrive on [`Socket::recv`] (cancel safe), sends are queued.
#[derive(Debug)]
pub(crate) struct Socket {
    out: mpsc::UnboundedSender<Out>,
    incoming: mpsc::UnboundedReceiver<Incoming>,
}

impl std::fmt::Debug for Out {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Out")
    }
}

impl Socket {
    /// Queues a text message.
    pub(crate) fn send(&self, text: String) {
        let _ = self.out.send(Out::Frame(TEXT, text.into_bytes()));
    }

    /// Queues a close frame; the socket ends once the server answers it (or breaks).
    pub(crate) fn close(&self, code: u16, reason: &str) {
        let _ = self.out.send(Out::Close(code, reason.to_owned()));
    }

    /// The next message, or how the socket closed (then again and again).
    pub(crate) async fn recv(&mut self) -> Incoming {
        self.incoming
            .recv()
            .await
            .unwrap_or_else(|| Incoming::Closed(1006, String::new()))
    }
}

fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    // The system's random source does not fail on supported platforms; a zero mask still
    // frames correctly.
    let _ = ring::rand::SystemRandom::new().fill(&mut bytes);
    bytes
}

/// `Sec-WebSocket-Accept` of a key.
fn accept_of(key: &str) -> String {
    let digest = ring::digest::digest(
        &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
        format!("{key}{GUID}").as_bytes(),
    );
    base64::engine::general_purpose::STANDARD.encode(digest.as_ref())
}

/// The `{error, message}` of a refused upgrade, else the body as text.
fn refusal(status: StatusCode, body: &[u8]) -> Error {
    let parsed: Option<serde_json::Value> = serde_json::from_slice(body).ok();
    let message = parsed
        .as_ref()
        .and_then(|v| {
            let message = v["message"].as_str()?;
            Some(match v["error"].as_str() {
                Some(code) => format!("{message} ({code})"),
                None => message.to_owned(),
            })
        })
        .unwrap_or_else(|| String::from_utf8_lossy(body).trim().to_owned());
    Error::Realtime(format!(
        "the realtime listener refused the connection (HTTP {}): {message}",
        status.as_u16()
    ))
}

/// Opens a WebSocket to `url` (`ws://` or `wss://`) with `client`'s TLS settings; no
/// credentials of the management API are sent.
///
/// # Errors
///
/// Not a WebSocket URL, the server cannot be reached or refuses the upgrade.
pub(crate) async fn connect(client: &Client, url: &str) -> Result<Socket, Error> {
    let http_url = if let Some(rest) = url.strip_prefix("wss://") {
        format!("https://{rest}")
    } else if let Some(rest) = url.strip_prefix("ws://") {
        format!("http://{rest}")
    } else {
        return Err(Error::Usage(format!("not a ws:// or wss:// URL: {url}")));
    };
    let key = base64::engine::general_purpose::STANDARD.encode(random::<16>());
    let request = Request::get(&http_url)
        .header(header::UPGRADE, "websocket")
        .header(header::CONNECTION, "Upgrade")
        .header(header::SEC_WEBSOCKET_KEY, &key)
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::USER_AGENT, format!("opngw-cli/{}", crate::VERSION))
        .body(Full::new(Bytes::new()))
        .map_err(|e| Error::Usage(format!("{url}: {e}")))?;
    // The address without its query (the public key is not a secret, but keep messages short).
    let host = http_url.split('?').next().unwrap_or_default().to_owned();
    let response = tokio::time::timeout(HANDSHAKE_TIMEOUT, client.http().request(request))
        .await
        .map_err(|_| Error::Http(format!("{host}: the WebSocket handshake timed out")))?
        .map_err(|e| Error::Http(format!("{host}: {e}")))?;
    let status = response.status();
    if status != StatusCode::SWITCHING_PROTOCOLS {
        let body = response
            .into_body()
            .collect()
            .await
            .map_or_else(|_| Bytes::new(), http_body_util::Collected::to_bytes);
        return Err(refusal(status, &body));
    }
    let accepted = response
        .headers()
        .get(header::SEC_WEBSOCKET_ACCEPT)
        .and_then(|v| v.to_str().ok())
        == Some(accept_of(&key).as_str());
    if !accepted {
        return Err(Error::Http(format!(
            "{host}: the server did not accept the WebSocket (Sec-WebSocket-Accept)"
        )));
    }
    let upgraded = tokio::time::timeout(HANDSHAKE_TIMEOUT, hyper::upgrade::on(response))
        .await
        .map_err(|_| Error::Http(format!("{host}: the WebSocket upgrade timed out")))?
        .map_err(|e| Error::Http(format!("{host}: the WebSocket upgrade failed: {e}")))?;
    Ok(start(TokioIo::new(upgraded)))
}

/// Runs the frames of an open connection: a writer task (masking every frame) and a reader task.
fn start<S>(stream: S) -> Socket
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (read, write) = tokio::io::split(stream);
    let (out, queued) = mpsc::unbounded_channel();
    let (deliver, incoming) = mpsc::unbounded_channel();
    tokio::spawn(writer(write, queued));
    tokio::spawn(reader(BufReader::new(read), out.clone(), deliver));
    Socket { out, incoming }
}

/// One client frame: FIN, masked.
fn frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(payload.len() + 14);
    bytes.push(0x80 | opcode);
    let n = payload.len();
    if let Ok(small @ 0..=125) = u8::try_from(n) {
        bytes.push(0x80 | small);
    } else if let Ok(medium) = u16::try_from(n) {
        bytes.push(0xFE);
        bytes.extend_from_slice(&medium.to_be_bytes());
    } else {
        bytes.push(0xFF);
        bytes.extend_from_slice(&u64::try_from(n).unwrap_or(u64::MAX).to_be_bytes());
    }
    let mask = random::<4>();
    bytes.extend_from_slice(&mask);
    bytes.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    bytes
}

async fn writer<W: AsyncWrite + Unpin>(mut write: W, mut queued: mpsc::UnboundedReceiver<Out>) {
    while let Some(next) = queued.recv().await {
        let (bytes, last) = match next {
            Out::Frame(opcode, payload) => (frame(opcode, &payload), false),
            Out::Close(code, reason) => {
                let mut payload = code.to_be_bytes().to_vec();
                payload.extend_from_slice(&reason.as_bytes()[..reason.len().min(120)]);
                (frame(CLOSE, &payload), true)
            }
        };
        if write.write_all(&bytes).await.is_err() || write.flush().await.is_err() || last {
            break;
        }
    }
}

/// Reads one frame: `(fin, opcode, payload)`.
async fn read_frame<R: AsyncRead + Unpin>(read: &mut R) -> std::io::Result<(bool, u8, Vec<u8>)> {
    let mut head = [0u8; 2];
    read.read_exact(&mut head).await?;
    let fin = head[0] & 0x80 != 0;
    let opcode = head[0] & 0x0F;
    let masked = head[1] & 0x80 != 0;
    let length = match head[1] & 0x7F {
        126 => u64::from(read.read_u16().await?),
        127 => read.read_u64().await?,
        n => u64::from(n),
    };
    if length > MAX_MESSAGE {
        return Err(std::io::Error::other(
            "a WebSocket message larger than 16 MiB",
        ));
    }
    let mut mask = [0u8; 4];
    if masked {
        read.read_exact(&mut mask).await?;
    }
    let mut payload = vec![0u8; usize::try_from(length).unwrap_or(0)];
    read.read_exact(&mut payload).await?;
    if masked {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
    }
    Ok((fin, opcode, payload))
}

async fn reader<R: AsyncRead + Unpin>(
    mut read: R,
    out: mpsc::UnboundedSender<Out>,
    deliver: mpsc::UnboundedSender<Incoming>,
) {
    let mut message: Option<(u8, Vec<u8>)> = None;
    let end = loop {
        let Ok((fin, opcode, payload)) = read_frame(&mut read).await else {
            break Incoming::Closed(1006, String::new());
        };
        match opcode {
            PING => {
                let _ = out.send(Out::Frame(PONG, payload));
            }
            PONG => {}
            CLOSE => {
                let (code, reason) = if payload.len() >= 2 {
                    (
                        u16::from_be_bytes([payload[0], payload[1]]),
                        String::from_utf8_lossy(&payload[2..]).into_owned(),
                    )
                } else {
                    (1005, String::new())
                };
                // Answer the close (the writer ends with it).
                let _ = out.send(Out::Close(code, String::new()));
                break Incoming::Closed(code, reason);
            }
            TEXT | BINARY | CONTINUATION => {
                let (kind, mut bytes) = match (opcode, message.take()) {
                    (CONTINUATION, Some(started)) => started,
                    (CONTINUATION, None) => {
                        break Incoming::Closed(1002, "a stray continuation".into());
                    }
                    (kind, _) => (kind, Vec::new()),
                };
                bytes.extend_from_slice(&payload);
                if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_MESSAGE {
                    break Incoming::Closed(1009, "a message larger than 16 MiB".into());
                }
                if !fin {
                    message = Some((kind, bytes));
                } else if kind == TEXT {
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    if deliver.send(Incoming::Text(text)).is_err() {
                        return;
                    }
                }
                // Binary messages are not spoken; they are skipped.
            }
            _ => break Incoming::Closed(1002, format!("unknown opcode {opcode}")),
        }
    };
    let _ = deliver.send(end);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The accept of RFC 6455 §1.3's example key.
    #[test]
    fn the_accept_matches_the_rfc() {
        assert_eq!(
            accept_of("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn client_frames_are_masked_and_sized() {
        for size in [0usize, 125, 126, 70_000] {
            let payload = vec![b'a'; size];
            let bytes = frame(TEXT, &payload);
            assert_eq!(bytes[0], 0x81);
            assert_eq!(bytes[1] & 0x80, 0x80, "masked");
            let header = match size {
                n if n < 126 => 2,
                n if n <= 65_535 => 4,
                _ => 10,
            };
            assert_eq!(bytes.len(), header + 4 + size);
        }
    }

    /// A server frame (unmasked).
    pub(crate) fn server_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0x80 | opcode];
        match payload.len() {
            n if n < 126 => bytes.push(u8::try_from(n).unwrap()),
            n if n <= 65_535 => {
                bytes.push(126);
                bytes.extend_from_slice(&u16::try_from(n).unwrap().to_be_bytes());
            }
            n => {
                bytes.push(127);
                bytes.extend_from_slice(&(n as u64).to_be_bytes());
            }
        }
        bytes.extend_from_slice(payload);
        bytes
    }

    /// Reads a client frame (masked) on the server side.
    pub(crate) async fn client_frame<R: AsyncRead + Unpin>(read: &mut R) -> (u8, Vec<u8>) {
        let (_, opcode, payload) = read_frame(read).await.unwrap();
        (opcode, payload)
    }

    /// Answers a WebSocket handshake on `stream` and returns the request line and headers.
    pub(crate) async fn handshake(stream: &mut tokio::net::TcpStream) -> String {
        let mut request = Vec::new();
        let mut byte = [0u8; 1];
        while !request.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).await.unwrap();
            request.push(byte[0]);
        }
        let request = String::from_utf8(request).unwrap();
        let key = request
            .lines()
            .find_map(|l| {
                let (name, value) = l.split_once(':')?;
                name.eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| value.trim().to_owned())
            })
            .unwrap();
        let answer = format!(
            "HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: Upgrade\r\nsec-websocket-accept: {}\r\n\r\n",
            accept_of(&key)
        );
        stream.write_all(answer.as_bytes()).await.unwrap();
        request
    }

    pub(crate) const OP_TEXT: u8 = TEXT;
    pub(crate) const OP_CLOSE: u8 = CLOSE;

    #[tokio::test]
    async fn texts_pings_fragments_and_the_close_code_come_through() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            handshake(&mut stream).await;
            let (opcode, payload) = client_frame(&mut stream).await;
            assert_eq!((opcode, payload.as_slice()), (TEXT, b"hello".as_slice()));
            stream.write_all(&server_frame(PING, b"p")).await.unwrap();
            let (opcode, payload) = client_frame(&mut stream).await;
            assert_eq!((opcode, payload.as_slice()), (PONG, b"p".as_slice()));
            // A fragmented text: "ab" + "c".
            stream.write_all(&[0x01, 2, b'a', b'b']).await.unwrap();
            stream.write_all(&[0x80, 1, b'c']).await.unwrap();
            let mut close = 4001u16.to_be_bytes().to_vec();
            close.extend_from_slice(b"kicked");
            stream
                .write_all(&server_frame(CLOSE, &close))
                .await
                .unwrap();
            let (opcode, _) = client_frame(&mut stream).await;
            assert_eq!(opcode, CLOSE);
        });
        let client = Client::new(&format!("http://{address}"), "opngw_rt_test", None).unwrap();
        let mut socket = connect(&client, &format!("ws://{address}/realtime/v1/websocket"))
            .await
            .unwrap();
        socket.send("hello".into());
        assert_eq!(socket.recv().await, Incoming::Text("abc".into()));
        assert_eq!(socket.recv().await, Incoming::Closed(4001, "kicked".into()));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_refused_upgrade_says_why() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer).await.unwrap();
            let body = r#"{"error":"too_many_connections","message":"the environment has 500 connections"}"#;
            let answer = format!(
                "HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(answer.as_bytes()).await.unwrap();
        });
        let client = Client::new(&format!("http://{address}"), "opngw_rt_test", None).unwrap();
        let error = connect(&client, &format!("ws://{address}/realtime/v1/websocket"))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "the realtime listener refused the connection (HTTP 429): the environment has 500 \
             connections (too_many_connections)"
        );
    }
}
