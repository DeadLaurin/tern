//! Minimal HTTP/1.1 test server used by the provider unit tests.
//!
//! Handlers are synchronous closures so tests can answer requests
//! deterministically; responses may be chunked to model streaming bodies.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::types::status_reason;

/// A captured HTTP request.
#[derive(Debug, Clone)]
pub struct TestRequest {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl TestRequest {
    /// Returns the first header value matching `name` (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// A canned HTTP response.
#[derive(Debug, Clone)]
pub struct TestResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub chunked: bool,
    pub delay_before_headers: Option<Duration>,
    pub delay_after_body: Option<Duration>,
}

impl TestResponse {
    pub fn new(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.into(),
            chunked: false,
            delay_before_headers: None,
            delay_after_body: None,
        }
    }

    /// A `200 OK` JSON response.
    pub fn json(body: impl Into<Vec<u8>>) -> Self {
        Self::new(200, body).header("Content-Type", "application/json")
    }

    /// A `200 OK` SSE response delivered with chunked encoding.
    pub fn sse(body: impl Into<Vec<u8>>) -> Self {
        Self::new(200, body)
            .header("Content-Type", "text/event-stream")
            .chunked()
    }

    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Sends the body using `Transfer-Encoding: chunked`.
    pub fn chunked(mut self) -> Self {
        self.chunked = true;
        self
    }

    /// Waits for `delay` before sending any response headers.
    pub fn delay_before_headers(mut self, delay: Duration) -> Self {
        self.delay_before_headers = Some(delay);
        self
    }

    /// Keeps the response open for `delay` after writing the body.
    pub fn delay_after_body(mut self, delay: Duration) -> Self {
        self.delay_after_body = Some(delay);
        self
    }
}

/// A running test server bound to an ephemeral loopback port.
pub struct TestServer {
    addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl TestServer {
    /// Starts a server that answers every request with `handler`.
    pub async fn spawn<F>(handler: F) -> Self
    where
        F: Fn(TestRequest) -> TestResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("test server address");
        let handler = Arc::new(handler);
        let task = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let _ = serve_connection(socket, handler).await;
                });
            }
        });
        Self { addr, task }
    }

    /// The server's base URL, for example `http://127.0.0.1:54321`.
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve_connection<F>(mut socket: TcpStream, handler: Arc<F>) -> io::Result<()>
where
    F: Fn(TestRequest) -> TestResponse + Send + Sync,
{
    loop {
        let Some(request) = read_request(&mut socket).await? else {
            return Ok(());
        };
        let response = handler(request);
        write_response(&mut socket, response).await?;
    }
}

async fn read_request(socket: &mut TcpStream) -> io::Result<Option<TestRequest>> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(position) = find_subslice(&buffer, b"\r\n\r\n") {
            break position + 4;
        }
        let read = socket.read(&mut chunk).await?;
        if read == 0 {
            return Ok(None);
        }
        buffer.extend_from_slice(&chunk[..read]);
    };

    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next().unwrap_or_default().split_whitespace();
    let method = request_line.next().unwrap_or_default().to_string();
    let path = request_line.next().unwrap_or_default().to_string();

    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }

    let content_length = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    while buffer.len() < header_end + content_length {
        let read = socket.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let end = (header_end + content_length).min(buffer.len());

    Ok(Some(TestRequest {
        method,
        path,
        headers,
        body: buffer[header_end..end].to_vec(),
    }))
}

async fn write_response(socket: &mut TcpStream, response: TestResponse) -> io::Result<()> {
    if let Some(delay) = response.delay_before_headers {
        tokio::time::sleep(delay).await;
    }
    let reason = status_reason(response.status);
    let mut head = if reason.is_empty() {
        format!("HTTP/1.1 {}\r\n", response.status)
    } else {
        format!("HTTP/1.1 {} {}\r\n", response.status, reason)
    };
    for (name, value) in &response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if response.chunked {
        head.push_str("Transfer-Encoding: chunked\r\n");
    } else {
        head.push_str(&format!("Content-Length: {}\r\n", response.body.len()));
    }
    head.push_str("\r\n");
    socket.write_all(head.as_bytes()).await?;

    if response.chunked {
        if !response.body.is_empty() {
            socket
                .write_all(format!("{:x}\r\n", response.body.len()).as_bytes())
                .await?;
            socket.write_all(&response.body).await?;
            socket.write_all(b"\r\n").await?;
        }
        socket.flush().await?;
        if let Some(delay) = response.delay_after_body {
            tokio::time::sleep(delay).await;
        }
        socket.write_all(b"0\r\n\r\n").await?;
    } else {
        socket.write_all(&response.body).await?;
    }
    socket.flush().await?;
    Ok(())
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
