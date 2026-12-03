//! A minimal HTTP/1.1 server used by this crate's unit tests.
//!
//! `reqwest` is the only HTTP dependency available here, so tests that need a
//! local origin implement the tiny subset of HTTP they require directly on a
//! `TcpListener`.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::error::status_text;

/// One request received by a [`TestServer`].
#[derive(Debug, Clone)]
pub(crate) struct TestRequest {
    /// HTTP method.
    pub method: String,
    /// Request target including the query string.
    pub path: String,
    /// Header name/value pairs; names are lowercased.
    pub headers: Vec<(String, String)>,
    /// Request body.
    pub body: Vec<u8>,
}

impl TestRequest {
    /// Returns a header value by case-insensitive name.
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(header, _)| *header == name)
            .map(|(_, value)| value.as_str())
    }

    /// Returns a percent-decoded query parameter.
    pub(crate) fn query_value(&self, key: &str) -> Option<String> {
        let query = self.path.split_once('?')?.1;
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.into_owned())
    }
}

/// One response produced by a [`TestServer`] handler.
#[derive(Debug, Clone)]
pub(crate) struct TestResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    delay: Option<Duration>,
}

impl TestResponse {
    /// Creates an empty response with `status`.
    pub(crate) fn new(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
            delay: None,
        }
    }

    /// Adds a response header.
    pub(crate) fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    /// Sets a UTF-8 body.
    pub(crate) fn with_body(mut self, body: impl Into<String>) -> Self {
        self.body = body.into().into_bytes();
        self
    }

    /// Sets a raw body.
    pub(crate) fn with_body_bytes(mut self, body: Vec<u8>) -> Self {
        self.body = body;
        self
    }

    /// Delays the response, which lets tests exercise timeouts.
    pub(crate) fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = Some(delay);
        self
    }

    /// A `200 OK` HTML response.
    pub(crate) fn html(body: impl Into<String>) -> Self {
        Self::new(200)
            .with_header("content-type", "text/html; charset=utf-8")
            .with_body(body)
    }

    /// A `200 OK` JSON response.
    pub(crate) fn json(body: impl Into<String>) -> Self {
        Self::new(200)
            .with_header("content-type", "application/json")
            .with_body(body)
    }

    /// A `302 Found` redirect to `location`.
    pub(crate) fn redirect(location: &str) -> Self {
        Self::new(302).with_header("location", location)
    }
}

type Handler = Arc<dyn Fn(&TestRequest) -> TestResponse + Send + Sync>;

/// A local HTTP server bound to a random loopback port.
pub(crate) struct TestServer {
    url: String,
    address: SocketAddr,
    requests: Arc<Mutex<Vec<TestRequest>>>,
    _shutdown: oneshot::Sender<()>,
}

impl TestServer {
    /// Starts a server whose responses are produced by `handler`.
    pub(crate) async fn start(
        handler: impl Fn(&TestRequest) -> TestResponse + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind test server");
        let address = listener.local_addr().expect("test server address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (shutdown, mut shutdown_rx) = oneshot::channel();
        let handler: Handler = Arc::new(handler);
        let recorded = requests.clone();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        let handler = handler.clone();
                        let recorded = recorded.clone();
                        tokio::spawn(async move {
                            serve_connection(stream, handler, recorded).await;
                        });
                    }
                }
            }
        });

        Self {
            url: format!("http://{address}"),
            address,
            requests,
            _shutdown: shutdown,
        }
    }

    /// The server's base URL.
    pub(crate) fn url(&self) -> String {
        self.url.clone()
    }

    /// The bound socket address.
    pub(crate) fn address(&self) -> SocketAddr {
        self.address
    }

    /// Snapshots the requests received so far.
    pub(crate) fn requests(&self) -> Vec<TestRequest> {
        self.requests
            .lock()
            .map(|recorded| recorded.clone())
            .unwrap_or_default()
    }
}

async fn serve_connection(
    mut stream: TcpStream,
    handler: Handler,
    recorded: Arc<Mutex<Vec<TestRequest>>>,
) {
    let Ok(request) = read_request(&mut stream).await else {
        return;
    };
    if let Ok(mut recorded) = recorded.lock() {
        recorded.push(request.clone());
    }

    let mut response = handler(&request);
    if let Some(delay) = response.delay.take() {
        tokio::time::sleep(delay).await;
    }
    let _ = write_response(&mut stream, &response).await;
}

async fn read_request(stream: &mut TcpStream) -> std::io::Result<TestRequest> {
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];

    loop {
        if let Some(end) = find_subsequence(&buffer, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
            let mut body = buffer[end + 4..].to_vec();

            let mut lines = head.split("\r\n");
            let request_line = lines.next().unwrap_or_default();
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or_default().to_string();
            let path = parts.next().unwrap_or_default().to_string();

            let mut headers = Vec::new();
            for line in lines {
                if let Some((name, value)) = line.split_once(':') {
                    headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
                }
            }

            let content_length = headers
                .iter()
                .find(|(name, _)| name == "content-length")
                .and_then(|(_, value)| value.parse::<usize>().ok())
                .unwrap_or(0);
            while body.len() < content_length {
                let read = stream.read(&mut chunk).await?;
                if read == 0 {
                    break;
                }
                body.extend_from_slice(&chunk[..read]);
            }
            body.truncate(content_length);

            return Ok(TestRequest {
                method,
                path,
                headers,
                body,
            });
        }

        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "connection closed before request head",
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

async fn write_response(stream: &mut TcpStream, response: &TestResponse) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\n",
        response.status,
        status_text(response.status)
    );
    for (name, value) in &response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        response.body.len()
    ));

    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&response.body).await?;
    stream.flush().await
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
