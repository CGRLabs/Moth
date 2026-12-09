//! HTTP transport for range-based downloading.
//!
//! Three behaviours are load-bearing:
//!
//! 1. **Range correctness** - a `206 Partial Content` is verified against the
//!    bytes we asked for. A server that answers `200 OK` to a range request is
//!    reported as [`ErrorCode::RangeUnsupported`] instead of silently writing
//!    the whole body at an offset.
//! 2. **Preconditions** - `ETag`/`Last-Modified` are sent back as `If-Range`
//!    so a changed remote file cannot be stitched onto old bytes. Weak ETags
//!    are never sent.
//! 3. **Redirects** - followed manually so the final URL is observable and
//!    credentials are removed when crossing origins.
//!
//! This is a direct port of the TypeScript `src/main/net/httpClient.ts`.

use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use moth_core::backoff::parse_retry_after;
use moth_core::if_range::select_if_range_validator;
use moth_core::{EngineError, ErrorCode, RemoteMetadata};
use reqwest::header::{
    ACCEPT_ENCODING, ACCEPT_RANGES, AUTHORIZATION, CONTENT_DISPOSITION, CONTENT_LENGTH,
    CONTENT_RANGE, CONTENT_TYPE, COOKIE, ETAG, HeaderMap, HeaderName, IF_RANGE, LAST_MODIFIED,
    LOCATION, PROXY_AUTHORIZATION, RANGE, RETRY_AFTER, USER_AGENT,
};
use reqwest::{Client, Method, Response};
use tokio::sync::watch;
use url::Url;

pub use reqwest::header::{HeaderMap as ResponseHeaders, HeaderName as Header, HeaderValue};

/// Same string as the TypeScript app so servers see one consistent client.
pub const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) MothDownloader/1.0";

pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub const IDLE_SOCKET_TIMEOUT: Duration = Duration::from_secs(20);

const MAX_REDIRECTS: usize = 5;

// ---------------------------------------------------------------------------
// Cancellation
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct CancelInner {
    flag: watch::Sender<bool>,
}

/// Cooperative cancellation for an in-flight request.
///
/// Cloning shares the same flag. This is the Rust analogue of the TypeScript
/// `AbortSignal`: cancelling aborts a pending request and stops the body
/// stream at the next chunk.
#[derive(Clone, Debug)]
pub struct CancelToken {
    inner: Arc<CancelInner>,
}

impl CancelToken {
    pub fn new() -> Self {
        let (flag, _receiver) = watch::channel(false);
        Self {
            inner: Arc::new(CancelInner { flag }),
        }
    }

    pub fn cancel(&self) {
        // `send_replace` stores the value even when nobody is subscribed.
        self.inner.flag.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.inner.flag.borrow()
    }

    /// Resolves once the token is cancelled.
    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let mut receiver = self.inner.flag.subscribe();
        loop {
            if *receiver.borrow() {
                return;
            }
            if receiver.changed().await.is_err() {
                return;
            }
        }
    }
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Public request/response types
// ---------------------------------------------------------------------------

/// Per-request knobs. Mirrors the TypeScript `ClientOptions`.
#[derive(Clone, Debug, Default)]
pub struct ClientOptions {
    /// Extra request headers. They override the default user agent but not
    /// `Accept-Encoding`, which is always forced to `identity`.
    pub headers: HeaderMap,
    pub user_agent: Option<String>,
    /// Overall timeout for establishing a response (not for consuming the body).
    pub timeout: Option<Duration>,
    pub max_redirects: Option<usize>,
    /// Cancels the request and the returned body stream.
    pub cancel: Option<CancelToken>,
}

impl ClientOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_headers(mut self, headers: HeaderMap) -> Self {
        self.headers = headers;
        self
    }

    pub fn with_header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        self.headers.insert(name, value);
        self
    }

    pub fn with_user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = Some(user_agent.into());
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn with_max_redirects(mut self, max_redirects: usize) -> Self {
        self.max_redirects = Some(max_redirects);
        self
    }

    pub fn with_cancel(mut self, token: CancelToken) -> Self {
        self.cancel = Some(token);
        self
    }
}

/// An inclusive byte-range request. Mirrors the TypeScript `RangeRequest`.
#[derive(Clone, Debug)]
pub struct RangeRequest {
    pub url: String,
    /// First byte, inclusive.
    pub start: u64,
    /// Last byte, inclusive.
    pub end: u64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub options: ClientOptions,
}

impl RangeRequest {
    pub fn new(url: impl Into<String>, start: u64, end: u64) -> Self {
        Self {
            url: url.into(),
            start,
            end,
            etag: None,
            last_modified: None,
            options: ClientOptions::default(),
        }
    }

    pub fn with_validators(mut self, etag: Option<String>, last_modified: Option<String>) -> Self {
        self.etag = etag;
        self.last_modified = last_modified;
        self
    }

    pub fn with_options(mut self, options: ClientOptions) -> Self {
        self.options = options;
        self
    }
}

/// A plain, non-range transfer request.
#[derive(Clone, Debug)]
pub struct FileRequest {
    pub url: String,
    pub options: ClientOptions,
}

impl FileRequest {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            options: ClientOptions::default(),
        }
    }

    pub fn with_options(mut self, options: ClientOptions) -> Self {
        self.options = options;
        self
    }
}

/// A response body stream. Yields chunks until EOF; a transport failure or a
/// cancellation becomes an [`EngineError`] item.
pub struct BodyStream {
    response: Response,
    url: String,
    cancel: Option<CancelToken>,
    finished: bool,
}

impl BodyStream {
    fn new(response: Response, url: String, cancel: Option<CancelToken>) -> Self {
        Self {
            response,
            url,
            cancel,
            finished: false,
        }
    }

    /// Pulls the next chunk of the body, or `None` at EOF.
    pub async fn next_chunk(&mut self) -> Option<Result<Vec<u8>, EngineError>> {
        if self.finished {
            return None;
        }
        if self.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
            self.finished = true;
            return Some(Err(EngineError::canceled()));
        }
        match self.response.chunk().await {
            Ok(Some(chunk)) => Some(Ok(chunk.to_vec())),
            Ok(None) => {
                self.finished = true;
                None
            }
            Err(error) => {
                self.finished = true;
                Some(Err(map_reqwest_error(error, &self.url)))
            }
        }
    }

    /// Collects the whole body, failing on the first transport error.
    pub async fn read_to_end(&mut self) -> Result<Vec<u8>, EngineError> {
        let mut out = Vec::new();
        while let Some(chunk) = self.next_chunk().await {
            out.extend_from_slice(&chunk?);
        }
        Ok(out)
    }
}

impl std::fmt::Debug for BodyStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BodyStream")
            .field("url", &self.url)
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

/// A validated HTTP response. Mirrors the TypeScript `RangeResponse`.
pub struct RangeResponse {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: BodyStream,
    /// Bytes the server says it will send for this range.
    pub content_length: u64,
    /// Total file size parsed from `Content-Range`, when disclosed.
    pub total_size: Option<u64>,
    /// `false` when the server ignored the Range header and sent the whole file.
    pub range_honored: bool,
    /// URL that actually served the bytes, after redirects.
    pub final_url: String,
    /// True when the server replied 416, i.e. the offset is past the end.
    pub range_not_satisfiable: bool,
}

impl std::fmt::Debug for RangeResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RangeResponse")
            .field("status", &self.status)
            .field("content_length", &self.content_length)
            .field("total_size", &self.total_size)
            .field("range_honored", &self.range_honored)
            .field("final_url", &self.final_url)
            .field("range_not_satisfiable", &self.range_not_satisfiable)
            .finish_non_exhaustive()
    }
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// Reusable reqwest client (connection pool + TLS config).
///
/// Creating one per request would discard the keep-alive pool that makes
/// parallel chunk transfers efficient, so callers should keep this around.
#[derive(Clone, Debug)]
pub struct HttpClient {
    client: Client,
}

impl HttpClient {
    pub fn new() -> Result<Self, EngineError> {
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(IDLE_SOCKET_TIMEOUT)
            .pool_max_idle_per_host(32)
            .build()
            .map_err(|error| {
                EngineError::new(
                    ErrorCode::Internal,
                    format!("Failed to build HTTP client: {error}"),
                )
                .with_source(error)
            })?;
        Ok(Self { client })
    }

    pub fn from_client(client: Client) -> Self {
        Self { client }
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Discovers remote metadata.
    ///
    /// `HEAD` is tried first because it costs no bandwidth, then a one-byte
    /// ranged `GET` verifies actual range support: HEAD metadata alone is not
    /// evidence that the server honours ranges. Fields from the ranged probe
    /// win; the size falls back to the HEAD value.
    pub async fn probe(
        &self,
        url: &str,
        mut options: ClientOptions,
    ) -> Result<RemoteMetadata, EngineError> {
        options.timeout = Some(options.timeout.unwrap_or(CONNECT_TIMEOUT));

        let head = self
            .send_following_redirects(url, Method::HEAD, &options)
            .await;
        let (response, final_url) = match head {
            Ok(result) => result,
            Err(error) => {
                tracing::debug!(url = %sanitize_url(url), %error, "HEAD probe failed; falling back to ranged GET");
                return self.probe_range(url, options).await;
            }
        };

        let status = response.status().as_u16();
        if status == 405 || status == 501 || status == 403 || !(200..400).contains(&status) {
            drop(response);
            return self.probe_range(url, options).await;
        }

        let head_metadata = read_metadata(&response, &final_url);
        drop(response);

        let ranged = self.probe_range(url, options).await?;
        Ok(merge_metadata(head_metadata, ranged))
    }

    /// Single-request probe: asks for byte 0 and reads metadata plus actual
    /// range support. Used where a `HEAD` first would only add a round trip.
    pub async fn probe_range(
        &self,
        url: &str,
        mut options: ClientOptions,
    ) -> Result<RemoteMetadata, EngineError> {
        options.timeout = Some(options.timeout.unwrap_or(CONNECT_TIMEOUT));

        let mut headers = build_headers(&options);
        headers.insert(RANGE, HeaderValue::from_static("bytes=0-0"));

        let (response, final_url) = self
            .send_following_redirects_with(url, Method::GET, &options, headers)
            .await?;
        let status = response.status().as_u16();

        if !(200..400).contains(&status) {
            let retry_after = header_string(response.headers(), RETRY_AFTER);
            drop(response);
            return Err(http_error(status, &final_url, retry_after.as_deref()));
        }

        let mut metadata = read_metadata(&response, &final_url);
        let content_range = header_string(response.headers(), CONTENT_RANGE);
        let range_supported = status == 206
            && content_range
                .as_deref()
                .and_then(parse_content_range)
                .is_some_and(|parsed| {
                    parsed.start == 0 && parsed.end == 0 && parsed.total.is_some()
                });
        // We only wanted the headers.
        drop(response);

        metadata.accept_ranges = range_supported;
        metadata.range_unsupported = !range_supported;
        Ok(metadata)
    }

    /// Opens an inclusive byte range.
    ///
    /// Validates the `206` window against the request before returning a body,
    /// so a hostile server cannot place the wrong bytes at an offset.
    pub async fn open_range(&self, request: RangeRequest) -> Result<RangeResponse, EngineError> {
        let RangeRequest {
            url,
            start,
            end,
            etag,
            last_modified,
            options,
        } = request;

        let mut headers = build_headers(&options);
        headers.insert(
            RANGE,
            HeaderValue::from_str(&format!("bytes={start}-{end}")).expect("range header is ASCII"),
        );

        // `If-Range` makes the server fall back to a full 200 if the entity
        // changed, which is then rejected instead of splicing mismatched bytes.
        // A weak ETag must never be sent: the server would correctly ignore it,
        // downgrade to 200, and the transfer would fail or corrupt.
        let validator = select_if_range_validator(etag.as_deref(), last_modified.as_deref());
        if validator.dropped_weak_etag {
            tracing::warn!(
                url = %sanitize_url(&url),
                etag = etag.as_deref().unwrap_or_default(),
                "Dropping weak ETag from If-Range; resuming without a validator"
            );
        }
        match validator.value {
            Some(value) => match HeaderValue::from_str(&value) {
                Ok(value) => {
                    headers.insert(IF_RANGE, value);
                }
                Err(_) => {
                    tracing::warn!(
                        url = %sanitize_url(&url),
                        "Ignoring an If-Range validator that is not a valid header value"
                    );
                }
            },
            None if etag.is_some() || last_modified.is_some() => {
                tracing::debug!(
                    url = %sanitize_url(&url),
                    "No usable If-Range validator for range request"
                );
            }
            None => {}
        }

        let (response, final_url) = self
            .send_following_redirects_with(&url, Method::GET, &options, headers)
            .await?;
        let status = response.status().as_u16();
        let response_headers = response.headers().clone();
        let cancel = options.cancel.clone();

        if status == 416 {
            return Ok(RangeResponse {
                status,
                headers: response_headers,
                body: BodyStream::new(response, final_url.clone(), cancel),
                content_length: 0,
                total_size: None,
                range_honored: false,
                final_url,
                range_not_satisfiable: true,
            });
        }

        if !(200..300).contains(&status) {
            let retry_after = header_string(&response_headers, RETRY_AFTER);
            drop(response);
            return Err(http_error(status, &final_url, retry_after.as_deref()));
        }

        let range_honored = status == 206;
        let content_range = header_string(&response_headers, CONTENT_RANGE);
        let parsed = content_range.as_deref().and_then(parse_content_range);
        let (reported_start, reported_end, total_size) = match parsed {
            Some(parsed) => (Some(parsed.start), Some(parsed.end), parsed.total),
            None => (None, None, None),
        };

        // The server ignored the Range header. The caller must not write this
        // body at an offset, so signal it clearly instead of corrupting.
        if !range_honored {
            drop(response);
            return Err(EngineError::new(
                ErrorCode::RangeUnsupported,
                format!(
                    "Server at {} ignored the Range header and returned the full file (HTTP {status}). \
                     This file cannot be downloaded in parallel or resumed safely.",
                    sanitize_url(&final_url)
                ),
            )
            .with_http_status(status)
            .retryable(false));
        }

        // A 206 without a usable Content-Range cannot be safely placed.
        let (reported_start, reported_end) = match (reported_start, reported_end) {
            (Some(start), Some(end)) => (start, end),
            _ => {
                drop(response);
                return Err(EngineError::new(
                    ErrorCode::Network,
                    "Server returned partial content without a valid Content-Range header",
                )
                .retryable(true));
            }
        };

        // Defensive: some servers return a shifted or wider 206 window.
        if reported_start != start || reported_end > end {
            drop(response);
            return Err(EngineError::new(
                ErrorCode::Network,
                format!(
                    "Server returned bytes {reported_start}-{reported_end} but bytes={start}-{end} was requested"
                ),
            )
            .retryable(true));
        }

        let range_length = reported_end - reported_start + 1;
        let length_header = header_string(&response_headers, CONTENT_LENGTH);
        let parsed_length = match length_header.as_deref() {
            Some(value) => match parse_u64_digits(value.trim()) {
                Some(length) => Some(length),
                None => {
                    drop(response);
                    return Err(EngineError::new(
                        ErrorCode::Network,
                        "Server returned inconsistent Content-Length and Content-Range headers",
                    )
                    .retryable(true));
                }
            },
            None => None,
        };
        if parsed_length.is_some_and(|length| length != range_length) {
            drop(response);
            return Err(EngineError::new(
                ErrorCode::Network,
                "Server returned inconsistent Content-Length and Content-Range headers",
            )
            .retryable(true));
        }
        let content_length = parsed_length.unwrap_or(range_length);

        Ok(RangeResponse {
            status,
            headers: response_headers,
            body: BodyStream::new(response, final_url.clone(), cancel),
            content_length,
            total_size,
            range_honored,
            final_url,
            range_not_satisfiable: false,
        })
    }

    /// Opens a non-range transfer. Such transfers always restart from byte zero.
    pub async fn open_file(&self, request: FileRequest) -> Result<RangeResponse, EngineError> {
        let FileRequest { url, options } = request;

        let (response, final_url) = self
            .send_following_redirects(&url, Method::GET, &options)
            .await?;
        let status = response.status().as_u16();
        let response_headers = response.headers().clone();

        if !(200..300).contains(&status) {
            let retry_after = header_string(&response_headers, RETRY_AFTER);
            drop(response);
            return Err(http_error(status, &final_url, retry_after.as_deref()));
        }
        if status != 200 {
            drop(response);
            return Err(EngineError::new(
                ErrorCode::Network,
                format!("Expected a full-file response but server returned HTTP {status}"),
            )
            .retryable(true));
        }

        let content_length = match header_string(&response_headers, CONTENT_LENGTH) {
            None => 0,
            Some(value) => match parse_u64_digits(value.trim()) {
                Some(length) => length,
                None => {
                    drop(response);
                    return Err(EngineError::new(
                        ErrorCode::Network,
                        "Server returned an invalid Content-Length for a full-file transfer",
                    )
                    .retryable(true));
                }
            },
        };

        Ok(RangeResponse {
            status,
            headers: response_headers,
            body: BodyStream::new(response, final_url.clone(), options.cancel),
            content_length,
            total_size: (content_length > 0).then_some(content_length),
            range_honored: false,
            final_url,
            range_not_satisfiable: false,
        })
    }

    async fn send_following_redirects(
        &self,
        url: &str,
        method: Method,
        options: &ClientOptions,
    ) -> Result<(Response, String), EngineError> {
        let headers = build_headers(options);
        self.send_following_redirects_with(url, method, options, headers)
            .await
    }

    /// Follows redirects manually so the final URL is observable and
    /// credentials are stripped when the origin changes.
    async fn send_following_redirects_with(
        &self,
        url: &str,
        method: Method,
        options: &ClientOptions,
        mut headers: HeaderMap,
    ) -> Result<(Response, String), EngineError> {
        let mut current = Url::parse(url).map_err(|error| {
            EngineError::new(
                ErrorCode::Network,
                format!("Invalid URL {}: {error}", sanitize_url(url)),
            )
            .retryable(false)
        })?;
        let max_redirects = options.max_redirects.unwrap_or(MAX_REDIRECTS);

        for _ in 0..=max_redirects {
            let request = self
                .client
                .request(method.clone(), current.clone())
                .headers(headers.clone());
            let response = send_with_guards(request, current.as_str(), options).await?;

            let status = response.status();
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let Some(location) = location else {
                return Ok((response, current.to_string()));
            };
            if !status.is_redirection() {
                return Ok((response, current.to_string()));
            }

            // Discard the redirect body so the connection can be reused.
            drop(response);

            let next = current.join(&location).map_err(|error| {
                EngineError::new(
                    ErrorCode::Network,
                    format!(
                        "Invalid redirect location from {}: {error}",
                        sanitize_url(current.as_str())
                    ),
                )
                .retryable(false)
            })?;

            if current.origin() != next.origin() {
                for name in [AUTHORIZATION, COOKIE, PROXY_AUTHORIZATION] {
                    headers.remove(name);
                }
            }
            tracing::debug!(
                from = %sanitize_url(current.as_str()),
                to = %sanitize_url(next.as_str()),
                status = status.as_u16(),
                "Following redirect"
            );
            current = next;
        }

        Err(EngineError::new(
            ErrorCode::Network,
            format!(
                "Exceeded {max_redirects} redirects starting at {}",
                sanitize_url(url)
            ),
        )
        .retryable(false))
    }
}

fn shared_client() -> Result<HttpClient, EngineError> {
    static SHARED: OnceLock<HttpClient> = OnceLock::new();
    if let Some(client) = SHARED.get() {
        return Ok(client.clone());
    }
    let client = HttpClient::new()?;
    let _ = SHARED.set(client.clone());
    Ok(SHARED.get().cloned().unwrap_or(client))
}

// ---------------------------------------------------------------------------
// Free functions (TypeScript-shaped API)
// ---------------------------------------------------------------------------

pub async fn probe(url: &str, options: ClientOptions) -> Result<RemoteMetadata, EngineError> {
    shared_client()?.probe(url, options).await
}

pub async fn probe_range(url: &str, options: ClientOptions) -> Result<RemoteMetadata, EngineError> {
    shared_client()?.probe_range(url, options).await
}

pub async fn open_range(request: RangeRequest) -> Result<RangeResponse, EngineError> {
    shared_client()?.open_range(request).await
}

pub async fn open_file(request: FileRequest) -> Result<RangeResponse, EngineError> {
    shared_client()?.open_file(request).await
}

// ---------------------------------------------------------------------------
// Request plumbing
// ---------------------------------------------------------------------------

async fn send_with_guards(
    request: reqwest::RequestBuilder,
    url: &str,
    options: &ClientOptions,
) -> Result<Response, EngineError> {
    let timeout = options.timeout.unwrap_or(REQUEST_TIMEOUT);
    let send = async {
        match &options.cancel {
            Some(token) => {
                tokio::select! {
                    _ = token.cancelled() => Err(EngineError::canceled()),
                    result = request.send() => result.map_err(|error| map_reqwest_error(error, url)),
                }
            }
            None => request
                .send()
                .await
                .map_err(|error| map_reqwest_error(error, url)),
        }
    };

    match tokio::time::timeout(timeout, send).await {
        Ok(result) => result,
        Err(_) => Err(EngineError::new(
            ErrorCode::Timeout,
            format!(
                "Request to {} timed out after {}ms",
                sanitize_url(url),
                timeout.as_millis()
            ),
        )
        .retryable(true)),
    }
}

fn build_headers(options: &ClientOptions) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let user_agent = options.user_agent.as_deref().unwrap_or(DEFAULT_USER_AGENT);
    let value = HeaderValue::from_str(user_agent)
        .or_else(|_| HeaderValue::from_str(DEFAULT_USER_AGENT))
        .expect("the default user agent is a valid header value");
    headers.insert(USER_AGENT, value);

    for (name, value) in &options.headers {
        headers.insert(name.clone(), value.clone());
    }

    // Mandatory: a transparent gzip would make byte offsets meaningless.
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    headers
}

fn map_reqwest_error(error: reqwest::Error, url: &str) -> EngineError {
    let target = sanitize_url(url);
    if error.is_timeout() {
        return EngineError::new(ErrorCode::Timeout, format!("Request to {target} timed out"))
            .retryable(true)
            .with_source(error);
    }
    if error.is_builder() {
        return EngineError::new(
            ErrorCode::Network,
            format!("Request to {target} is invalid: {error}"),
        )
        .retryable(false)
        .with_source(error);
    }
    EngineError::new(
        ErrorCode::Network,
        format!("Request to {target} failed: {error}"),
    )
    .retryable(true)
    .with_source(error)
}

/// Strips query and fragment before a URL reaches a log or an error message.
fn sanitize_url(value: &str) -> String {
    match Url::parse(value) {
        Ok(mut url) => {
            url.set_query(None);
            url.set_fragment(None);
            url.to_string()
        }
        Err(_) => "[remote URL]".to_string(),
    }
}

// ---------------------------------------------------------------------------
// Response classification
// ---------------------------------------------------------------------------

/// Translates an error status into a classified [`EngineError`].
fn http_error(status: u16, url: &str, retry_after: Option<&str>) -> EngineError {
    let code = if status == 429 {
        ErrorCode::HttpTooManyRequests
    } else if status >= 500 {
        ErrorCode::HttpServerError
    } else if status == 403 && retry_after.is_some() {
        ErrorCode::HttpTooManyRequests
    } else {
        ErrorCode::HttpClientError
    };

    let delay_ms = retry_after.and_then(|header| parse_retry_after(Some(header), now_ms()));
    let hint = match delay_ms {
        Some(delay_ms) => format!(" (retry after {}s)", delay_ms.div_ceil(1000)),
        None => String::new(),
    };

    EngineError::new(
        code,
        format!("HTTP {status} from {}{hint}", sanitize_url(url)),
    )
    .with_http_status(status)
    // 4xx other than 408/429 will not fix themselves.
    .retryable(status >= 500 || status == 408 || status == 429)
}

fn read_metadata(response: &Response, final_url: &str) -> RemoteMetadata {
    let headers = response.headers();
    let status = response.status().as_u16();

    let mut size = header_string(headers, CONTENT_RANGE)
        .as_deref()
        .and_then(content_range_total);
    if size.is_none() && status == 200 {
        // For a 200, Content-Length is the file size. For a 206 it is only
        // the slice length, which Content-Range would have told us.
        size = header_string(headers, CONTENT_LENGTH)
            .as_deref()
            .and_then(|value| parse_u64_digits(value.trim()));
    }

    let accept_ranges_header = header_string(headers, ACCEPT_RANGES)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let accept_ranges = accept_ranges_header.contains("bytes") || status == 206;

    RemoteMetadata {
        final_url: final_url.to_string(),
        size,
        accept_ranges,
        etag: header_string(headers, ETAG),
        last_modified: header_string(headers, LAST_MODIFIED),
        content_type: header_string(headers, CONTENT_TYPE),
        content_disposition: header_string(headers, CONTENT_DISPOSITION),
        range_unsupported: status == 200 && accept_ranges_header.is_empty(),
    }
}

fn merge_metadata(head: RemoteMetadata, ranged: RemoteMetadata) -> RemoteMetadata {
    RemoteMetadata {
        final_url: ranged.final_url,
        size: ranged.size.or(head.size),
        accept_ranges: ranged.accept_ranges,
        etag: ranged.etag.or(head.etag),
        last_modified: ranged.last_modified.or(head.last_modified),
        content_type: ranged.content_type.or(head.content_type),
        content_disposition: ranged.content_disposition.or(head.content_disposition),
        range_unsupported: ranged.range_unsupported,
    }
}

fn header_string(headers: &HeaderMap, name: HeaderName) -> Option<String> {
    headers
        .get(name)
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
}

// ---------------------------------------------------------------------------
// Content-Range parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedContentRange {
    start: u64,
    end: u64,
    total: Option<u64>,
}

fn parse_u64_digits(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

/// Strict `bytes start-end/total|*` parser (the TypeScript regex).
fn parse_content_range(value: &str) -> Option<ParsedContentRange> {
    let trimmed = value.trim();
    let unit_end = trimmed.find(char::is_whitespace)?;
    if !trimmed[..unit_end].eq_ignore_ascii_case("bytes") {
        return None;
    }
    let rest = trimmed[unit_end..].trim_start();
    let (range, total) = rest.split_once('/')?;
    if total.contains('/') {
        return None;
    }
    let (start, end) = range.split_once('-')?;
    if end.contains('-') {
        return None;
    }
    let start = parse_u64_digits(start)?;
    let end = parse_u64_digits(end)?;
    if end < start {
        return None;
    }
    let total = if total == "*" {
        None
    } else {
        Some(parse_u64_digits(total)?)
    };
    Some(ParsedContentRange { start, end, total })
}

/// Lenient total extraction used for metadata (`/\/(\d+)\s*$/`).
fn content_range_total(value: &str) -> Option<u64> {
    let (_, total) = value.rsplit_once('/')?;
    parse_u64_digits(total.trim_end())
}

// ---------------------------------------------------------------------------
// Clock
// ---------------------------------------------------------------------------

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_parses_strict_form() {
        assert_eq!(
            parse_content_range("bytes 10-19/100"),
            Some(ParsedContentRange {
                start: 10,
                end: 19,
                total: Some(100)
            })
        );
        assert_eq!(
            parse_content_range("BYTES 0-0/*"),
            Some(ParsedContentRange {
                start: 0,
                end: 0,
                total: None
            })
        );
        assert_eq!(parse_content_range("bytes 10-19"), None);
        assert_eq!(parse_content_range("bytes 10-19/"), None);
        assert_eq!(parse_content_range("bytes 19-10/100"), None);
        assert_eq!(parse_content_range("items 0-1/2"), None);
        assert_eq!(parse_content_range("bytes 0 -1/2"), None);
    }

    #[test]
    fn content_range_total_is_lenient_like_the_ts_client() {
        assert_eq!(content_range_total("bytes 0-9/1234"), Some(1234));
        assert_eq!(content_range_total("bytes 0-9/*"), None);
        assert_eq!(content_range_total("bytes 0-9/12  "), Some(12));
        assert_eq!(content_range_total("garbage"), None);
    }
}
