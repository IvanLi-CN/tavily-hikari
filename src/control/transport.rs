//! Minimal HTTP/1.1 transport for the control-plane placement providers.
//!
//! Docker Engine and the Caddy admin API are both plain HTTP/1.1 servers that the control
//! role reaches over a Unix socket or a socket-proxy TCP endpoint. The project already
//! depends on `reqwest` for outbound control-plane calls, but it cannot dial Unix sockets,
//! so this module keeps a small, allocation-conscious client that only needs what those two
//! providers use: one request, one response, `Content-Length` or chunked framing.

use std::path::PathBuf;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};

/// Hard cap on a provider response; Docker container lists stay far below it.
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_HEAD_BYTES: usize = 64 * 1024;

/// Where an HTTP provider listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Endpoint {
    Unix(PathBuf),
    Tcp(String),
}

impl Endpoint {
    /// Parses `unix:///path/to.sock` or `tcp://host:port`.
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        if let Some(path) = raw.strip_prefix("unix://") {
            let path = path.trim();
            if path.is_empty() {
                return Err("unix endpoint has an empty path".to_string());
            }
            return Ok(Self::Unix(PathBuf::from(path)));
        }
        if let Some(host) = raw.strip_prefix("tcp://") {
            let host = host.trim();
            if host.is_empty() {
                return Err("tcp endpoint has an empty host".to_string());
            }
            return Ok(Self::Tcp(host.to_string()));
        }
        Err(format!(
            "unsupported provider endpoint '{raw}'; expected unix:// or tcp://"
        ))
    }
}

#[derive(Debug)]
pub(crate) struct HttpResponse {
    pub(crate) status: u16,
    pub(crate) body: Vec<u8>,
}

impl HttpResponse {
    pub(crate) fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// Sends one request and reads the complete response.
pub(crate) async fn request(
    endpoint: &Endpoint,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<HttpResponse, String> {
    send(
        endpoint,
        method,
        path,
        body,
        timeout,
        None,
        MAX_RESPONSE_BYTES,
    )
    .await
}

/// Sends one request with an optional bearer credential (core drain fast path).
pub(crate) async fn request_with_headers(
    endpoint: &Endpoint,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    timeout: Duration,
    bearer: Option<&str>,
) -> Result<HttpResponse, String> {
    send(
        endpoint,
        method,
        path,
        body,
        timeout,
        bearer,
        MAX_RESPONSE_BYTES,
    )
    .await
}

/// Sends one bodiless request whose response may exceed a document.
///
/// The image pull answers with a progress stream that runs for the whole transfer, so the
/// document cap would abort a cold multi-layer pull after its layers were already stored.
pub(crate) async fn request_stream(
    endpoint: &Endpoint,
    method: &str,
    path: &str,
    timeout: Duration,
    max_bytes: usize,
) -> Result<HttpResponse, String> {
    send(endpoint, method, path, None, timeout, None, max_bytes).await
}

#[allow(clippy::too_many_arguments)]
async fn send(
    endpoint: &Endpoint,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    timeout: Duration,
    bearer: Option<&str>,
    max_bytes: usize,
) -> Result<HttpResponse, String> {
    let exchange = async {
        match endpoint {
            Endpoint::Unix(socket) => {
                let stream = UnixStream::connect(socket)
                    .await
                    .map_err(|error| format!("connect {}: {error}", socket.display()))?;
                exchange(stream, method, path, body, bearer, max_bytes).await
            }
            Endpoint::Tcp(address) => {
                let stream = TcpStream::connect(address)
                    .await
                    .map_err(|error| format!("connect {address}: {error}"))?;
                exchange(stream, method, path, body, bearer, max_bytes).await
            }
        }
    };
    tokio::time::timeout(timeout, exchange)
        .await
        .map_err(|_| format!("{method} {path} timed out after {timeout:?}"))?
}

async fn exchange<S>(
    mut stream: S,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    bearer: Option<&str>,
    max_bytes: usize,
) -> Result<HttpResponse, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let length = body.map_or(0, <[u8]>::len);
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\n\
         Host: localhost\r\n\
         Accept: application/json\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {length}\r\n\
         Connection: close\r\n\
         \r\n"
    );
    if let Some(bearer) = bearer {
        let header_end = head.len() - 2;
        head.insert_str(header_end, &format!("Authorization: Bearer {bearer}\r\n"));
    }
    stream
        .write_all(head.as_bytes())
        .await
        .map_err(|error| format!("write request head: {error}"))?;
    if let Some(body) = body {
        stream
            .write_all(body)
            .await
            .map_err(|error| format!("write request body: {error}"))?;
    }
    stream
        .flush()
        .await
        .map_err(|error| format!("flush request: {error}"))?;

    let mut raw = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        let read = stream
            .read(&mut buffer)
            .await
            .map_err(|error| format!("read response: {error}"))?;
        if read == 0 {
            break;
        }
        raw.extend_from_slice(&buffer[..read]);
        if raw.len() > max_bytes {
            return Err(format!("provider response exceeded {max_bytes} bytes"));
        }
    }
    parse_response(&raw)
}

fn parse_response(raw: &[u8]) -> Result<HttpResponse, String> {
    let head_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| "provider response has no header terminator".to_string())?;
    if head_end > MAX_HEAD_BYTES {
        return Err(format!(
            "provider response headers exceeded {MAX_HEAD_BYTES} bytes"
        ));
    }
    let head = std::str::from_utf8(&raw[..head_end])
        .map_err(|error| format!("provider response headers are not UTF-8: {error}"))?;
    let mut lines = head.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| "provider response has no status line".to_string())?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| format!("invalid provider status line '{status_line}'"))?
        .parse::<u16>()
        .map_err(|error| format!("invalid provider status '{status_line}': {error}"))?;

    let mut content_length = None;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        match name.as_str() {
            "content-length" => {
                content_length = value.parse::<usize>().ok();
            }
            "transfer-encoding" => {
                chunked = value
                    .split(',')
                    .any(|coding| coding.trim().eq_ignore_ascii_case("chunked"));
            }
            _ => {}
        }
    }

    let body = &raw[head_end + 4..];
    let body = if chunked {
        decode_chunked(body)?
    } else if let Some(length) = content_length {
        body.get(..length).unwrap_or(body).to_vec()
    } else {
        body.to_vec()
    };
    Ok(HttpResponse { status, body })
}

fn decode_chunked(mut body: &[u8]) -> Result<Vec<u8>, String> {
    let mut decoded = Vec::new();
    loop {
        let line_end = body
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or_else(|| "chunked body has no size line".to_string())?;
        let size_line = std::str::from_utf8(&body[..line_end])
            .map_err(|error| format!("chunk size is not UTF-8: {error}"))?;
        let size_text = size_line.split(';').next().unwrap_or(size_line).trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|error| format!("invalid chunk size '{size_text}': {error}"))?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Ok(decoded);
        }
        let chunk = body
            .get(..size)
            .ok_or_else(|| "chunked body ended inside a chunk".to_string())?;
        decoded.extend_from_slice(chunk);
        body = body
            .get(size + 2..)
            .ok_or_else(|| "chunked body ended before the chunk terminator".to_string())?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    async fn serve_once(response: &'static [u8]) -> (String, tokio::task::JoinHandle<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address").to_string();
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            // Consume the declared body before answering. Stopping at the head terminator
            // would answer while the client is still writing: closing the socket with body
            // bytes in flight resets the peer's write, so the client reports a broken pipe
            // instead of the response.
            let mut framing: Option<(usize, usize)> = None;
            loop {
                if let Some((head_end, body_len)) = framing
                    && request.len() >= head_end + 4 + body_len
                {
                    break;
                }
                let read = socket.read(&mut buffer).await.expect("read");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
                if framing.is_none()
                    && let Some(head_end) = request.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    framing = Some((head_end, declared_content_length(&request[..head_end])));
                }
            }
            socket.write_all(response).await.expect("write");
            socket.shutdown().await.expect("shutdown");
            request
        });
        (address, handle)
    }

    /// `Content-Length` of a request head, matched case-insensitively; absent means no body.
    fn declared_content_length(head: &[u8]) -> usize {
        String::from_utf8_lossy(head)
            .split("\r\n")
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if !name.eq_ignore_ascii_case("content-length") {
                    return None;
                }
                value.trim().parse::<usize>().ok()
            })
            .unwrap_or(0)
    }

    #[tokio::test]
    async fn parses_content_length_responses() {
        let (address, handle) = serve_once(
            b"HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: 12\r\n\r\n{\"Id\":\"abc\"}",
        )
        .await;
        let endpoint = Endpoint::parse(&format!("tcp://{address}")).expect("endpoint");
        let response = request(
            &endpoint,
            "POST",
            "/containers/create",
            Some(b"{}"),
            Duration::from_secs(5),
        )
        .await
        .expect("response");
        assert_eq!(response.status, 201);
        assert_eq!(response.body_text(), "{\"Id\":\"abc\"}");
        let sent = String::from_utf8(handle.await.expect("join")).expect("utf8");
        assert!(sent.starts_with("POST /containers/create HTTP/1.1\r\n"));
        assert!(sent.contains("Content-Length: 2\r\n"));
        assert!(sent.ends_with("\r\n\r\n{}"));
    }

    /// A body larger than one socket read must be fully consumed before the answer.
    ///
    /// This is the regression guard for the harness closing on a half-written request: the
    /// client's remaining body write then fails with a broken pipe instead of returning the
    /// response, which surfaced as an intermittent failure whenever parallel tests widened
    /// the window.
    #[tokio::test]
    async fn serves_a_request_body_larger_than_one_read() {
        let (address, handle) =
            serve_once(b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\nok").await;
        let endpoint = Endpoint::parse(&format!("tcp://{address}")).expect("endpoint");
        let body = vec![b'x'; 4 * 1024 * 1024];
        let response = request(
            &endpoint,
            "POST",
            "/containers/create",
            Some(&body),
            Duration::from_secs(10),
        )
        .await
        .expect("response");
        assert_eq!(response.status, 201);
        let sent = handle.await.expect("join");
        let head_end = sent
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("head terminator");
        assert_eq!(sent.len() - (head_end + 4), body.len());
    }

    #[tokio::test]
    async fn parses_chunked_responses() {
        let (address, handle) = serve_once(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\n[{\"a\"\r\n4\r\n:1}]\r\n0\r\n\r\n",
        )
        .await;
        let endpoint = Endpoint::parse(&format!("tcp://{address}")).expect("endpoint");
        let response = request(
            &endpoint,
            "GET",
            "/containers/json",
            None,
            Duration::from_secs(5),
        )
        .await
        .expect("response");
        assert_eq!(response.status, 200);
        assert_eq!(response.body_text(), "[{\"a\":1}]");
        handle.await.expect("join");
    }

    #[test]
    fn parses_unix_and_tcp_endpoints() {
        assert_eq!(
            Endpoint::parse("unix:///var/run/docker.sock").expect("unix"),
            Endpoint::Unix(PathBuf::from("/var/run/docker.sock"))
        );
        assert_eq!(
            Endpoint::parse("tcp://socket-proxy:2375").expect("tcp"),
            Endpoint::Tcp("socket-proxy:2375".to_string())
        );
        assert!(Endpoint::parse("http://localhost:2375").is_err());
        assert!(Endpoint::parse("unix://").is_err());
    }
}
