//! Integration tests for `moth_net::http_client` against a real, deliberately
//! hostile HTTP/1.1 server on 127.0.0.1.
//!
//! The server is hand-rolled on tokio so tests can do things a well-behaved
//! framework refuses to do: declare one `Content-Length` and send fewer bytes,
//! destroy the socket mid-body, answer `200` to a `Range` request, or return a
//! shifted `Content-Range`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use moth_core::ErrorCode;
use moth_net::http_client::{
    CancelToken, ClientOptions, FileRequest, Header, HeaderValue, RangeRequest, open_file,
    open_range, probe, probe_range,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

// ---------------------------------------------------------------------------
// Miniature hostile HTTP server
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct TestRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
}

impl TestRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

#[derive(Debug, Clone)]
struct TestResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    /// Write this many body bytes, then destroy the socket.
    drop_after: Option<usize>,
    delay: Option<Duration>,
}

impl TestResponse {
    fn new(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
            drop_after: None,
            delay: None,
        }
    }

    fn header(mut self, name: impl Into<String>, value: impl ToString) -> Self {
        self.headers.push((name.into(), value.to_string()));
        self
    }

    fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self
    }
}

struct TestServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<TestRequest>>>,
}

impl TestServer {
    async fn start<F>(handler: F) -> Self
    where
        F: Fn(&TestRequest) -> TestResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("test server address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let requests_for_task = Arc::clone(&requests);
        let handler: Arc<dyn Fn(&TestRequest) -> TestResponse + Send + Sync> = Arc::new(handler);

        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let requests = Arc::clone(&requests_for_task);
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    serve_connection(socket, requests, handler).await;
                });
            }
        });

        Self { addr, requests }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    fn requests(&self) -> Vec<TestRequest> {
        self.requests.lock().expect("requests lock").clone()
    }
}

async fn serve_connection(
    mut socket: TcpStream,
    requests: Arc<Mutex<Vec<TestRequest>>>,
    handler: Arc<dyn Fn(&TestRequest) -> TestResponse + Send + Sync>,
) {
    let Some(request) = read_request(&mut socket).await else {
        return;
    };
    requests
        .lock()
        .expect("requests lock")
        .push(request.clone());
    let response = handler(&request);
    write_response(&mut socket, &request, response).await;
}

async fn read_request(socket: &mut TcpStream) -> Option<TestRequest> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = find(&buffer, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..position]);
            let mut lines = head.split("\r\n");
            let mut request_line = lines.next()?.split_whitespace();
            let method = request_line.next()?.to_string();
            let path = request_line.next()?.to_string();
            let mut headers = HashMap::new();
            for line in lines {
                if let Some((name, value)) = line.split_once(':') {
                    headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
                }
            }
            return Some(TestRequest {
                method,
                path,
                headers,
            });
        }
    }
}

async fn write_response(socket: &mut TcpStream, request: &TestRequest, response: TestResponse) {
    if let Some(delay) = response.delay {
        tokio::time::sleep(delay).await;
    }

    let mut head = format!(
        "HTTP/1.1 {} {}\r\nConnection: close\r\n",
        response.status,
        reason_phrase(response.status)
    );
    let declares_length = response
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-length"));
    if !declares_length && request.method != "HEAD" {
        head.push_str(&format!("content-length: {}\r\n", response.body.len()));
    }
    for (name, value) in &response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");

    if socket.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    let body: &[u8] = if request.method == "HEAD" {
        &[]
    } else {
        &response.body
    };
    match response.drop_after {
        Some(cut) => {
            let cut = cut.min(body.len());
            let _ = socket.write_all(&body[..cut]).await;
            let _ = socket.flush().await;
            // Returning drops the connection mid-message: a FIN before the
            // declared Content-Length has been sent.
        }
        None => {
            let _ = socket.write_all(body).await;
            let _ = socket.shutdown().await;
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        206 => "Partial Content",
        302 => "Found",
        307 => "Temporary Redirect",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        416 => "Range Not Satisfiable",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

// ---------------------------------------------------------------------------
// Configurable file server, mirroring test/helpers/testServer.ts
// ---------------------------------------------------------------------------

const LAST_MODIFIED: &str = "Wed, 15 Nov 2023 07:33:20 GMT";

struct FileServer {
    body: Vec<u8>,
    etag: Option<String>,
    last_modified: Option<String>,
    support_ranges: bool,
    advertise_ranges: bool,
    truncate_by: Option<usize>,
    drop_after_bytes: Option<usize>,
    omit_content_length: bool,
    send_validators: bool,
    head_status: Option<u16>,
    override_status: Option<u16>,
    retry_after: Option<String>,
    redirect_hops: usize,
    fail_first: AtomicUsize,
    delay: Option<Duration>,
}

impl FileServer {
    fn new(body: Vec<u8>) -> Self {
        Self {
            body,
            etag: Some("\"v1\"".to_string()),
            last_modified: Some(LAST_MODIFIED.to_string()),
            support_ranges: true,
            advertise_ranges: true,
            truncate_by: None,
            drop_after_bytes: None,
            omit_content_length: false,
            send_validators: true,
            head_status: None,
            override_status: None,
            retry_after: None,
            redirect_hops: 0,
            fail_first: AtomicUsize::new(0),
            delay: None,
        }
    }

    fn handle(&self, request: &TestRequest) -> TestResponse {
        let mut response = self.handle_inner(request);
        response.delay = self.delay;
        response
    }

    fn handle_inner(&self, request: &TestRequest) -> TestResponse {
        let (hop, _path) = split_redirect_path(&request.path);
        if hop > 0 {
            return TestResponse::new(307).header("location", format!("/r{}/file.bin", hop - 1));
        }

        if self.fail_first.load(Ordering::SeqCst) > 0 {
            self.fail_first.fetch_sub(1, Ordering::SeqCst);
            return TestResponse::new(self.override_status.unwrap_or(503)).header(
                "retry-after",
                self.retry_after.clone().unwrap_or_else(|| "0".into()),
            );
        }

        if let Some(status) = self.override_status {
            let mut response = TestResponse::new(status);
            if let Some(retry_after) = &self.retry_after {
                response = response.header("retry-after", retry_after.clone());
            }
            return response;
        }

        if request.method == "HEAD" {
            if let Some(status) = self.head_status {
                return TestResponse::new(status);
            }
            let mut response =
                TestResponse::new(200).header("content-type", "application/octet-stream");
            if !self.omit_content_length {
                response = response.header("content-length", self.body.len());
            }
            return self.advertise(self.validators(response));
        }

        let if_range_ok = match request.header("if-range") {
            None => true,
            Some(candidate) => {
                let candidate = candidate.trim();
                if candidate
                    .get(..2)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("w/"))
                {
                    false
                } else {
                    Some(candidate) == self.etag.as_deref()
                        || Some(candidate) == self.last_modified.as_deref()
                }
            }
        };

        if let Some(range_header) = request.header("range") {
            if self.support_ranges && if_range_ok {
                if let Some((start, requested_end)) = parse_range_header(range_header) {
                    let last = self.body.len().saturating_sub(1) as u64;
                    if self.body.is_empty() || start > last {
                        return TestResponse::new(416)
                            .header("content-range", format!("bytes */{}", self.body.len()));
                    }
                    let end = requested_end.unwrap_or(last).min(last);
                    let slice = self.body[start as usize..=end as usize].to_vec();
                    let mut response = TestResponse::new(206)
                        .header(
                            "content-range",
                            format!("bytes {start}-{end}/{}", self.body.len()),
                        )
                        .header("content-length", slice.len())
                        .header("content-type", "application/octet-stream");
                    response = self.advertise(self.validators(response));
                    let mut payload = slice;
                    if let Some(truncate) = self.truncate_by {
                        payload.truncate(payload.len().saturating_sub(truncate));
                    }
                    response.body = payload;
                    response.drop_after = self.drop_after_bytes;
                    return response;
                }
            }
        }

        let mut payload = self.body.clone();
        if let Some(truncate) = self.truncate_by {
            payload.truncate(payload.len().saturating_sub(truncate));
        }
        let mut response =
            TestResponse::new(200).header("content-type", "application/octet-stream");
        if !self.omit_content_length {
            // Deliberately the full body length even when truncating: a
            // truncated response must look like an incomplete message.
            response = response.header("content-length", self.body.len());
        }
        response = self.advertise(self.validators(response));
        response.body = payload;
        response.drop_after = self.drop_after_bytes;
        response
    }

    fn validators(&self, response: TestResponse) -> TestResponse {
        if !self.send_validators {
            return response;
        }
        let mut response = response;
        if let Some(etag) = &self.etag {
            response = response.header("etag", etag.clone());
        }
        if let Some(last_modified) = &self.last_modified {
            response = response.header("last-modified", last_modified.clone());
        }
        response
    }

    fn advertise(&self, response: TestResponse) -> TestResponse {
        if self.advertise_ranges {
            response.header("accept-ranges", "bytes")
        } else {
            response
        }
    }
}

async fn start_file_server(file: FileServer) -> TestServer {
    let file = Arc::new(file);
    TestServer::start(move |request| file.handle(request)).await
}

fn split_redirect_path(path: &str) -> (usize, &str) {
    if let Some(rest) = path.strip_prefix("/r") {
        if let Some((digits, tail)) = rest.split_once('/') {
            if let Ok(hop) = digits.parse::<usize>() {
                return (hop, tail);
            }
        }
    }
    (0, path)
}

fn parse_range_header(value: &str) -> Option<(u64, Option<u64>)> {
    let rest = value.trim().strip_prefix("bytes=")?;
    let (start, end) = rest.split_once('-')?;
    let start = start.parse().ok()?;
    let end = if end.is_empty() {
        None
    } else {
        Some(end.parse().ok()?)
    };
    Some((start, end))
}

/// Deterministic, compressible content (same xorshift as the TS helper).
fn make_body(size: usize, seed: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(size);
    let mut state = seed;
    for _ in 0..size {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        out.push((state & 0xff) as u8);
    }
    out
}

fn expect_error<T: std::fmt::Debug>(
    result: Result<T, moth_core::EngineError>,
    code: ErrorCode,
) -> moth_core::EngineError {
    match result {
        Ok(value) => panic!("expected {code:?}, got Ok({value:?})"),
        Err(error) => {
            assert_eq!(error.code, code, "unexpected error: {error}");
            error
        }
    }
}

async fn drain_body_until_error(
    body: &mut moth_net::http_client::BodyStream,
) -> (usize, ErrorCode) {
    let mut seen = 0usize;
    loop {
        match body.next_chunk().await {
            Some(Ok(chunk)) => seen += chunk.len(),
            Some(Err(error)) => return (seen, error.code),
            None => panic!("expected the body to fail, but it ended cleanly after {seen} bytes"),
        }
    }
}

// ---------------------------------------------------------------------------
// probe / probe_range
// ---------------------------------------------------------------------------

#[tokio::test]
async fn probe_confirms_range_support_with_a_one_byte_get() {
    let body = make_body(8192, 7);
    let server = start_file_server(FileServer::new(body.clone())).await;

    let metadata = probe(&server.url("/file.bin"), ClientOptions::new())
        .await
        .expect("probe");

    assert_eq!(metadata.size, Some(body.len() as u64));
    assert!(metadata.accept_ranges);
    assert!(!metadata.range_unsupported);
    assert_eq!(metadata.etag.as_deref(), Some("\"v1\""));
    assert_eq!(metadata.last_modified.as_deref(), Some(LAST_MODIFIED));
    assert_eq!(metadata.final_url, server.url("/file.bin"));

    let requests = server.requests();
    assert_eq!(requests[0].method, "HEAD");
    assert!(
        requests
            .iter()
            .any(|request| request.method == "GET" && request.header("range") == Some("bytes=0-0")),
        "probe must confirm range support with a one-byte GET"
    );
}

#[tokio::test]
async fn probe_falls_back_to_ranged_get_when_head_is_405() {
    let body = make_body(4096, 3);
    let mut file = FileServer::new(body.clone());
    file.head_status = Some(405);
    let server = start_file_server(file).await;

    let metadata = probe(&server.url("/file.bin"), ClientOptions::new())
        .await
        .expect("probe");

    assert_eq!(metadata.size, Some(body.len() as u64));
    assert!(metadata.accept_ranges);
    assert!(!metadata.range_unsupported);
    assert!(
        server
            .requests()
            .iter()
            .any(|request| request.method == "GET")
    );
}

#[tokio::test]
async fn probe_falls_back_to_ranged_get_when_head_is_403() {
    let body = make_body(1024, 4);
    let mut file = FileServer::new(body.clone());
    file.head_status = Some(403);
    let server = start_file_server(file).await;

    let metadata = probe(&server.url("/file.bin"), ClientOptions::new())
        .await
        .expect("probe");

    assert_eq!(metadata.size, Some(body.len() as u64));
    assert!(metadata.accept_ranges);
}

#[tokio::test]
async fn probe_does_not_trust_head_range_advertisement() {
    let body = make_body(2048, 5);
    let mut file = FileServer::new(body.clone());
    // HEAD advertises ranges, but GET ignores Range and returns the whole file.
    file.advertise_ranges = true;
    file.support_ranges = false;
    let server = start_file_server(file).await;

    let metadata = probe(&server.url("/file.bin"), ClientOptions::new())
        .await
        .expect("probe");

    assert!(!metadata.accept_ranges);
    assert!(metadata.range_unsupported);
    // The 200 response still discloses the size through Content-Length.
    assert_eq!(metadata.size, Some(body.len() as u64));
}

#[tokio::test]
async fn probe_recovers_size_from_ranged_get_when_head_omits_content_length() {
    let body = make_body(3000, 6);
    let mut file = FileServer::new(body.clone());
    file.omit_content_length = true;
    let server = start_file_server(file).await;

    let metadata = probe(&server.url("/file.bin"), ClientOptions::new())
        .await
        .expect("probe");

    assert_eq!(metadata.size, Some(body.len() as u64));
    assert!(metadata.accept_ranges);
}

#[tokio::test]
async fn probe_range_makes_a_single_ranged_get() {
    let body = make_body(512, 8);
    let server = start_file_server(FileServer::new(body.clone())).await;

    let metadata = probe_range(&server.url("/file.bin"), ClientOptions::new())
        .await
        .expect("probe_range");

    assert_eq!(metadata.size, Some(body.len() as u64));
    assert!(metadata.accept_ranges);
    assert!(!metadata.range_unsupported);

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].header("range"), Some("bytes=0-0"));
}

#[tokio::test]
async fn probe_range_reports_unsupported_when_server_ignores_range() {
    let mut file = FileServer::new(make_body(512, 9));
    file.support_ranges = false;
    let server = start_file_server(file).await;

    let metadata = probe_range(&server.url("/file.bin"), ClientOptions::new())
        .await
        .expect("probe_range");

    assert!(!metadata.accept_ranges);
    assert!(metadata.range_unsupported);
}

// ---------------------------------------------------------------------------
// open_range: happy path and validators
// ---------------------------------------------------------------------------

#[tokio::test]
async fn open_range_returns_the_requested_slice() {
    let body = make_body(4096, 10);
    let server = start_file_server(FileServer::new(body.clone())).await;

    let mut response = open_range(RangeRequest::new(server.url("/file.bin"), 100, 199))
        .await
        .expect("open_range");

    assert_eq!(response.status, 206);
    assert_eq!(response.content_length, 100);
    assert_eq!(response.total_size, Some(body.len() as u64));
    assert!(response.range_honored);
    assert!(!response.range_not_satisfiable);
    assert_eq!(response.final_url, server.url("/file.bin"));

    let data = response.body.read_to_end().await.expect("body");
    assert_eq!(data, &body[100..=199]);
}

#[tokio::test]
async fn open_range_accepts_a_clipped_tail() {
    let body = make_body(100, 11);
    let server = start_file_server(FileServer::new(body.clone())).await;

    let mut response = open_range(RangeRequest::new(server.url("/file.bin"), 90, 999))
        .await
        .expect("open_range");

    assert_eq!(response.content_length, 10);
    assert_eq!(response.total_size, Some(100));
    let data = response.body.read_to_end().await.expect("body");
    assert_eq!(data, &body[90..100]);
}

#[tokio::test]
async fn open_range_forces_identity_and_never_sends_a_weak_etag() {
    let server = start_file_server(FileServer::new(make_body(1024, 12))).await;

    // Weak ETag: dropped, and Last-Modified must NOT be used as a fallback.
    let weak = open_range(
        RangeRequest::new(server.url("/file.bin"), 0, 9).with_validators(
            Some("W/\"weak\"".to_string()),
            Some(LAST_MODIFIED.to_string()),
        ),
    )
    .await
    .expect("weak etag request");
    drop(weak);

    // Strong ETag: sent verbatim.
    let strong = open_range(
        RangeRequest::new(server.url("/file.bin"), 0, 9)
            .with_validators(Some("\"v1\"".to_string()), Some(LAST_MODIFIED.to_string())),
    )
    .await
    .expect("strong etag request");
    drop(strong);

    // No ETag: Last-Modified is used.
    let stamp = open_range(
        RangeRequest::new(server.url("/file.bin"), 0, 9)
            .with_validators(None, Some(LAST_MODIFIED.to_string())),
    )
    .await
    .expect("last-modified request");
    drop(stamp);

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    for request in &requests {
        assert_eq!(request.header("accept-encoding"), Some("identity"));
    }
    assert_eq!(requests[0].header("if-range"), None);
    assert_eq!(requests[1].header("if-range"), Some("\"v1\""));
    assert_eq!(requests[2].header("if-range"), Some(LAST_MODIFIED));
}

#[tokio::test]
async fn open_range_rejects_a_full_body_for_a_range_request() {
    let mut file = FileServer::new(make_body(1024, 13));
    file.support_ranges = false;
    let server = start_file_server(file).await;

    let error = expect_error(
        open_range(RangeRequest::new(server.url("/file.bin"), 0, 9)).await,
        ErrorCode::RangeUnsupported,
    );
    assert!(!error.retryable);
    assert_eq!(error.http_status, Some(200));
}

#[tokio::test]
async fn open_range_rejects_a_stale_if_range_downgrade() {
    let server = start_file_server(FileServer::new(make_body(1024, 14))).await;

    // The server's ETag is "v1"; sending "old" makes it answer 200 with the
    // whole file, which must never be written at an offset.
    let error = expect_error(
        open_range(
            RangeRequest::new(server.url("/file.bin"), 0, 9)
                .with_validators(Some("\"old\"".to_string()), None),
        )
        .await,
        ErrorCode::RangeUnsupported,
    );
    assert!(!error.retryable);
}

// ---------------------------------------------------------------------------
// open_range: hostile 206 responses
// ---------------------------------------------------------------------------

#[tokio::test]
async fn open_range_rejects_a_shifted_content_range() {
    let server = TestServer::start(|_| {
        TestResponse::new(206)
            .header("content-range", "bytes 5-8/100")
            .header("content-length", "4")
            .body(vec![0u8; 4])
    })
    .await;

    let error = expect_error(
        open_range(RangeRequest::new(server.url("/file"), 10, 19)).await,
        ErrorCode::Network,
    );
    assert!(error.retryable);
}

#[tokio::test]
async fn open_range_rejects_a_wider_content_range() {
    let server = TestServer::start(|_| {
        TestResponse::new(206)
            .header("content-range", "bytes 10-25/100")
            .header("content-length", "16")
            .body(vec![0u8; 16])
    })
    .await;

    let error = expect_error(
        open_range(RangeRequest::new(server.url("/file"), 10, 19)).await,
        ErrorCode::Network,
    );
    assert!(error.retryable);
}

#[tokio::test]
async fn open_range_rejects_inconsistent_content_length() {
    let server = TestServer::start(|_| {
        TestResponse::new(206)
            .header("content-range", "bytes 10-19/100")
            .header("content-length", "5")
            .body(vec![0u8; 5])
    })
    .await;

    let error = expect_error(
        open_range(RangeRequest::new(server.url("/file"), 10, 19)).await,
        ErrorCode::Network,
    );
    assert!(error.retryable);
}

#[tokio::test]
async fn open_range_rejects_partial_content_without_content_range() {
    let server = TestServer::start(|_| {
        TestResponse::new(206)
            .header("content-length", "10")
            .body(vec![0u8; 10])
    })
    .await;

    let error = expect_error(
        open_range(RangeRequest::new(server.url("/file"), 0, 9)).await,
        ErrorCode::Network,
    );
    assert!(error.retryable);
}

#[tokio::test]
async fn open_range_handles_an_unknown_total_size() {
    let server = TestServer::start(|_| {
        TestResponse::new(206)
            .header("content-range", "bytes 0-1/*")
            .header("content-length", "2")
            .body(vec![1u8, 2])
    })
    .await;

    let mut response = open_range(RangeRequest::new(server.url("/file"), 0, 1))
        .await
        .expect("open_range");
    assert_eq!(response.total_size, None);
    assert_eq!(response.content_length, 2);
    assert_eq!(response.body.read_to_end().await.expect("body"), vec![1, 2]);
}

#[tokio::test]
async fn open_range_surfaces_a_truncated_body_as_a_network_error() {
    let mut file = FileServer::new(make_body(1024, 15));
    file.truncate_by = Some(3);
    let server = start_file_server(file).await;

    let mut response = open_range(RangeRequest::new(server.url("/file.bin"), 0, 99))
        .await
        .expect("headers are valid");
    assert_eq!(response.content_length, 100);

    let (seen, code) = drain_body_until_error(&mut response.body).await;
    assert_eq!(code, ErrorCode::Network);
    assert!(seen < 100);
}

#[tokio::test]
async fn open_range_surfaces_a_dropped_socket_as_a_network_error() {
    let mut file = FileServer::new(make_body(4096, 16));
    file.drop_after_bytes = Some(8);
    let server = start_file_server(file).await;

    let mut response = open_range(RangeRequest::new(server.url("/file.bin"), 0, 999))
        .await
        .expect("headers are valid");
    assert_eq!(response.content_length, 1000);

    let (seen, code) = drain_body_until_error(&mut response.body).await;
    assert_eq!(code, ErrorCode::Network);
    assert!(seen < 1000);
}

// ---------------------------------------------------------------------------
// open_range: redirects
// ---------------------------------------------------------------------------

#[tokio::test]
async fn open_range_follows_same_origin_redirects_and_keeps_credentials() {
    let body = make_body(1024, 17);
    let mut file = FileServer::new(body.clone());
    file.redirect_hops = 2;
    let server = start_file_server(file).await;

    let options = ClientOptions::new().with_header(
        Header::from_static("authorization"),
        HeaderValue::from_static("Bearer same-origin"),
    );
    let mut response =
        open_range(RangeRequest::new(server.url("/r2/file.bin"), 0, 9).with_options(options))
            .await
            .expect("open_range");

    assert_eq!(response.final_url, server.url("/r0/file.bin"));
    let data = response.body.read_to_end().await.expect("body");
    assert_eq!(data, &body[0..10]);

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    for request in &requests {
        assert_eq!(request.header("authorization"), Some("Bearer same-origin"));
    }
    assert_eq!(requests[0].path, "/r2/file.bin");
}

#[tokio::test]
async fn open_range_strips_credentials_across_origins() {
    let body = make_body(1024, 18);
    let destination = start_file_server(FileServer::new(body.clone())).await;
    let destination_url = destination.url("/file.bin");
    let redirector = TestServer::start(move |_| {
        TestResponse::new(302).header("location", destination_url.clone())
    })
    .await;

    let options = ClientOptions::new()
        .with_header(
            Header::from_static("authorization"),
            HeaderValue::from_static("Bearer private-token"),
        )
        .with_header(
            Header::from_static("cookie"),
            HeaderValue::from_static("session=private"),
        )
        .with_header(
            Header::from_static("proxy-authorization"),
            HeaderValue::from_static("Basic private"),
        )
        .with_header(
            Header::from_static("x-download-option"),
            HeaderValue::from_static("preserved"),
        );

    let mut response =
        open_range(RangeRequest::new(redirector.url("/redirect"), 0, 9).with_options(options))
            .await
            .expect("open_range");

    assert_eq!(response.final_url, destination.url("/file.bin"));
    let _ = response.body.read_to_end().await.expect("body");

    // The first hop did receive the credentials...
    let first_hop = redirector.requests();
    assert_eq!(
        first_hop[0].header("authorization"),
        Some("Bearer private-token")
    );

    // ...but the cross-origin destination must not.
    let second_hop = destination.requests();
    assert_eq!(second_hop.len(), 1);
    assert_eq!(second_hop[0].header("authorization"), None);
    assert_eq!(second_hop[0].header("cookie"), None);
    assert_eq!(second_hop[0].header("proxy-authorization"), None);
    assert_eq!(second_hop[0].header("x-download-option"), Some("preserved"));
}

#[tokio::test]
async fn open_range_fails_after_too_many_redirects() {
    let mut file = FileServer::new(make_body(64, 19));
    file.redirect_hops = 6;
    let server = start_file_server(file).await;

    let error = expect_error(
        open_range(RangeRequest::new(server.url("/r6/file.bin"), 0, 9)).await,
        ErrorCode::Network,
    );
    assert!(!error.retryable);
    assert_eq!(server.requests().len(), 6);
}

// ---------------------------------------------------------------------------
// open_range: 416 and HTTP status classification
// ---------------------------------------------------------------------------

#[tokio::test]
async fn open_range_reports_416_instead_of_throwing() {
    let body = make_body(128, 20);
    let server = start_file_server(FileServer::new(body.clone())).await;

    let response = open_range(RangeRequest::new(
        server.url("/file.bin"),
        body.len() as u64 + 10,
        body.len() as u64 + 20,
    ))
    .await
    .expect("416 is a response, not an error");

    assert_eq!(response.status, 416);
    assert!(response.range_not_satisfiable);
    assert!(!response.range_honored);
    assert_eq!(response.content_length, 0);
}

async fn open_with_status(status: u16, retry_after: Option<&str>) -> moth_core::EngineError {
    let mut file = FileServer::new(make_body(64, 21));
    file.override_status = Some(status);
    file.retry_after = retry_after.map(str::to_string);
    let server = start_file_server(file).await;
    expect_error(
        open_range(RangeRequest::new(server.url("/file.bin"), 0, 9)).await,
        match status {
            429 => ErrorCode::HttpTooManyRequests,
            403 if retry_after.is_some() => ErrorCode::HttpTooManyRequests,
            status if status >= 500 => ErrorCode::HttpServerError,
            _ => ErrorCode::HttpClientError,
        },
    )
}

#[tokio::test]
async fn open_range_classifies_http_statuses() {
    let too_many = open_with_status(429, None).await;
    assert!(too_many.retryable);
    assert_eq!(too_many.http_status, Some(429));

    let server_error = open_with_status(503, None).await;
    assert!(server_error.retryable);
    assert_eq!(server_error.http_status, Some(503));

    let forbidden = open_with_status(403, Some("120")).await;
    // TS parity: 403 + Retry-After is classified as throttling but is NOT retryable.
    assert!(!forbidden.retryable);
    assert!(
        forbidden.message.contains("retry after 120s"),
        "{}",
        forbidden.message
    );

    let client_error = open_with_status(400, None).await;
    assert!(!client_error.retryable);

    let request_timeout = open_with_status(408, None).await;
    assert!(request_timeout.retryable);
}

#[tokio::test]
async fn probe_redacts_signed_query_parameters_from_errors() {
    let mut file = FileServer::new(make_body(64, 22));
    file.override_status = Some(403);
    let server = start_file_server(file).await;

    let error = expect_error(
        probe(
            &server.url("/videoplayback?sig=private-token"),
            ClientOptions::new(),
        )
        .await,
        ErrorCode::HttpClientError,
    );
    assert!(
        !error.message.contains("private-token"),
        "{}",
        error.message
    );
}

// ---------------------------------------------------------------------------
// open_file
// ---------------------------------------------------------------------------

#[tokio::test]
async fn open_file_returns_the_full_body() {
    let body = make_body(2048, 23);
    let server = start_file_server(FileServer::new(body.clone())).await;

    let mut response = open_file(FileRequest::new(server.url("/file.bin")))
        .await
        .expect("open_file");

    assert_eq!(response.status, 200);
    assert_eq!(response.content_length, body.len() as u64);
    assert_eq!(response.total_size, Some(body.len() as u64));
    assert!(!response.range_honored);
    assert!(!response.range_not_satisfiable);
    let data = response.body.read_to_end().await.expect("body");
    assert_eq!(data, body);
}

#[tokio::test]
async fn open_file_rejects_a_partial_response() {
    let server = TestServer::start(|_| {
        TestResponse::new(206)
            .header("content-range", "bytes 0-1/2")
            .header("content-length", "2")
            .body(vec![1u8, 2])
    })
    .await;

    let error = expect_error(
        open_file(FileRequest::new(server.url("/file"))).await,
        ErrorCode::Network,
    );
    assert!(error.retryable);
}

#[tokio::test]
async fn open_file_classifies_a_404() {
    let mut file = FileServer::new(make_body(16, 24));
    file.override_status = Some(404);
    let server = start_file_server(file).await;

    let error = expect_error(
        open_file(FileRequest::new(server.url("/file.bin"))).await,
        ErrorCode::HttpClientError,
    );
    assert!(!error.retryable);
    assert_eq!(error.http_status, Some(404));
}

// ---------------------------------------------------------------------------
// Timeouts and cancellation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn open_range_times_out_waiting_for_headers() {
    let mut file = FileServer::new(make_body(64, 25));
    file.delay = Some(Duration::from_millis(500));
    let server = start_file_server(file).await;

    let error = expect_error(
        open_range(
            RangeRequest::new(server.url("/file.bin"), 0, 9)
                .with_options(ClientOptions::new().with_timeout(Duration::from_millis(50))),
        )
        .await,
        ErrorCode::Timeout,
    );
    assert!(error.retryable);
}

#[tokio::test]
async fn open_range_honours_a_pre_cancelled_token() {
    let server = start_file_server(FileServer::new(make_body(64, 26))).await;
    let token = CancelToken::new();
    token.cancel();

    let error = expect_error(
        open_range(
            RangeRequest::new(server.url("/file.bin"), 0, 9)
                .with_options(ClientOptions::new().with_cancel(token)),
        )
        .await,
        ErrorCode::Canceled,
    );
    assert!(!error.retryable);
}
