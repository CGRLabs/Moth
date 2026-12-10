//! Repository inspection: fetch the Hub API JSON and turn it into a bounded,
//! validated [`Inspection`].
//!
//! Only repository metadata is fetched - never file bytes. All remote fields
//! are untrusted: paths are validated, sizes coerced and the listing capped, so
//! a hostile or huge repository cannot stall a caller.

use std::future::Future;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use moth_core::{EngineError, ErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::file::{FileStorage, Folder, RepoFile, infer_quantization, infer_shard};
use crate::reference::{RepoRef, api_base, encode_component, parse_repo_url};

/// Hard cap on tree entries processed per inspection.
pub const MAX_ENTRIES: usize = 5_000;

const TIMEOUT: Duration = Duration::from_secs(15);
const USER_AGENT: &str = "MothDownloadManager/1.0";
const GATED_NOTE: &str = "Metadata is visible. Accept the conditions on Hugging Face, then hand off with the browser extension so Moth can use your access.";

/// Raw response from one JSON fetch.
#[derive(Debug, Clone, PartialEq)]
pub struct JsonResponse {
    pub status: u16,
    pub body: Option<Value>,
}

impl JsonResponse {
    pub fn new(status: u16, body: Option<Value>) -> Self {
        Self { status, body }
    }

    /// A successful response with a JSON body.
    pub fn ok(body: Value) -> Self {
        Self {
            status: 200,
            body: Some(body),
        }
    }

    /// A non-success response; the Hub API error body is not used.
    pub fn error(status: u16) -> Self {
        Self { status, body: None }
    }
}

/// Minimal injectable JSON transport so inspection is testable offline.
///
/// Implementations must return the HTTP status even for non-success responses;
/// [`inspect`] decides what 401/403/404 mean.
pub trait JsonFetcher {
    fn fetch_json(
        &self,
        url: &str,
        token: Option<&str>,
    ) -> impl Future<Output = Result<JsonResponse, EngineError>> + Send;
}

/// Parsed folder listing, already capped and validated.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedTree {
    pub files: Vec<RepoFile>,
    pub folders: Vec<Folder>,
    pub truncated: bool,
}

/// Everything the UI needs to draw one inspected folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Inspection {
    #[serde(rename = "ref")]
    pub repo_ref: RepoRef,
    pub title: String,
    pub gated: bool,
    pub files: Vec<RepoFile>,
    pub folders: Vec<Folder>,
    pub truncated: bool,
    pub total_size: u64,
    /// Unix epoch milliseconds, matching the TypeScript `Date.now()` shape.
    pub fetched_at: i64,
    pub note: Option<String>,
}

fn as_string(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn as_size(value: Option<&Value>) -> u64 {
    match value {
        Some(Value::Number(number)) => {
            if let Some(size) = number.as_u64() {
                size
            } else if let Some(size) = number.as_i64() {
                if size >= 0 { size as u64 } else { 0 }
            } else if let Some(size) = number.as_f64() {
                if size.is_finite() && size >= 0.0 {
                    size.floor().min(u64::MAX as f64) as u64
                } else {
                    0
                }
            } else {
                0
            }
        }
        _ => 0,
    }
}

fn safe_path(value: &Value) -> Option<String> {
    let path = as_string(value)?;
    let parts = path
        .split('/')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    if parts.is_empty() {
        return None;
    }
    if parts
        .iter()
        .any(|part| *part == "." || *part == ".." || part.contains('\\') || part.contains('\0'))
    {
        return None;
    }
    Some(parts.join("/"))
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// True when the repository metadata marks the repo as gated.
///
/// The Hub has used booleans and strings (`"auto"`, `"manual"`) over time, so
/// anything that is not absent, null or false counts as gated.
pub fn metadata_is_gated(body: Option<&Value>) -> bool {
    match body.and_then(|body| body.get("gated")) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(_) => true,
    }
}

/// Parses and validates one folder tree listing.
///
/// Invalid entries are skipped individually; the entry cap counts raw entries
/// (valid or not) exactly like the TypeScript service, so `truncated` means
/// "the API returned more than we are willing to look at".
pub fn parse_tree_entries(entries: &[Value]) -> ParsedTree {
    let truncated = entries.len() > MAX_ENTRIES;
    let mut files = Vec::new();
    let mut folders = Vec::new();
    for entry in entries.iter().take(MAX_ENTRIES) {
        let Some(object) = entry.as_object() else {
            continue;
        };
        let Some(path) = object.get("path").and_then(safe_path) else {
            continue;
        };
        let name = path.rsplit('/').next().unwrap_or(path.as_str()).to_string();
        match object.get("type").and_then(Value::as_str) {
            Some("directory") => folders.push(Folder { path, name }),
            Some("file") => {
                let lfs = object.get("lfs").and_then(Value::as_object);
                let lfs_oid = lfs.and_then(|lfs| lfs.get("oid")).and_then(as_string);
                let xet_hash = object.get("xetHash").and_then(as_string);
                let size = as_size(
                    lfs.and_then(|lfs| lfs.get("size"))
                        .or_else(|| object.get("size")),
                );
                let extension = match name.rfind('.') {
                    Some(dot) if dot > 0 => name[dot + 1..].to_ascii_lowercase(),
                    _ => String::new(),
                };
                let storage = if xet_hash.is_some() {
                    FileStorage::Xet
                } else if lfs_oid.is_some() {
                    FileStorage::Lfs
                } else {
                    FileStorage::Git
                };
                files.push(RepoFile {
                    path: path.clone(),
                    name: name.clone(),
                    size,
                    extension,
                    storage,
                    lfs_oid: lfs_oid.filter(|oid| is_sha256_hex(oid)),
                    xet_hash,
                    quantization: infer_quantization(&name),
                    shard: infer_shard(&path),
                });
            }
            _ => {}
        }
    }
    ParsedTree {
        files,
        folders,
        truncated,
    }
}

pub(crate) fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn group_thousands(value: usize) -> String {
    let digits = value.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// Inspects one folder of a repository.
///
/// Recursive browsing is done by calling this again with a folder URL. A 404 on
/// the repository metadata is a clear "repository not found" error; 401/403 on
/// either request marks the inspection as gated rather than failing it, so the
/// UI can explain what to do.
pub async fn inspect<F: JsonFetcher>(
    fetcher: &F,
    raw_url: &str,
    token: Option<&str>,
) -> Result<Inspection, EngineError> {
    let repo_ref = parse_repo_url(raw_url).ok_or_else(|| {
        EngineError::new(
            ErrorCode::PreconditionFailed,
            "Not a Hugging Face model or dataset URL",
        )
    })?;

    let api = api_base(&repo_ref);
    let metadata = fetcher.fetch_json(&api, token).await?;
    let mut gated = metadata_is_gated(metadata.body.as_ref());
    if matches!(metadata.status, 401 | 403) {
        gated = true;
    }
    if metadata.status == 404 {
        return Err(EngineError::new(
            ErrorCode::PreconditionFailed,
            "Hugging Face repository not found",
        ));
    }

    let folder_path = if repo_ref.tree_path.is_empty() {
        String::new()
    } else {
        let path = repo_ref
            .tree_path
            .split('/')
            .map(encode_component)
            .collect::<Vec<_>>()
            .join("/");
        format!("/{path}")
    };
    let tree_url = format!(
        "{api}/tree/{}{folder_path}",
        encode_component(&repo_ref.revision)
    );
    let tree = fetcher.fetch_json(&tree_url, token).await?;
    if matches!(tree.status, 401 | 403) {
        gated = true;
    }

    let entries = tree
        .body
        .as_ref()
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let ParsedTree {
        files,
        folders,
        truncated,
    } = parse_tree_entries(entries);
    let total_size = files
        .iter()
        .fold(0u64, |sum, file| sum.saturating_add(file.size));
    let note = if gated {
        Some(GATED_NOTE.to_string())
    } else if truncated {
        Some(format!(
            "Showing the first {} entries. Open a folder to narrow the list.",
            group_thousands(MAX_ENTRIES)
        ))
    } else {
        None
    };
    let title = format!("{}/{}", repo_ref.owner, repo_ref.repo);

    tracing::debug!(
        repo = %title,
        kind = ?repo_ref.kind,
        path = %repo_ref.tree_path,
        files = files.len(),
        folders = folders.len(),
        gated,
        truncated,
        "inspected Hugging Face repository"
    );

    Ok(Inspection {
        repo_ref,
        title,
        gated,
        files,
        folders,
        truncated,
        total_size,
        fetched_at: now_millis(),
        note,
    })
}

/// `reqwest`-backed [`JsonFetcher`] using rustls.
#[derive(Debug, Clone)]
pub struct ReqwestJsonFetcher {
    client: reqwest::Client,
}

impl ReqwestJsonFetcher {
    pub fn new() -> Result<Self, EngineError> {
        let client = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .user_agent(USER_AGENT)
            .build()
            .map_err(|error| {
                EngineError::new(
                    ErrorCode::Internal,
                    "Could not build the Hugging Face HTTP client",
                )
                .with_source(error)
            })?;
        Ok(Self { client })
    }

    /// Reuses an existing client, for callers that already own one.
    pub fn with_client(client: reqwest::Client) -> Self {
        Self { client }
    }
}

fn transport_error(error: reqwest::Error) -> EngineError {
    let code = if error.is_timeout() {
        ErrorCode::Timeout
    } else {
        ErrorCode::Network
    };
    EngineError::new(code, format!("Hugging Face request failed: {error}"))
        .retryable(true)
        .with_source(error)
}

impl JsonFetcher for ReqwestJsonFetcher {
    async fn fetch_json(
        &self,
        url: &str,
        token: Option<&str>,
    ) -> Result<JsonResponse, EngineError> {
        let mut request = self
            .client
            .get(url)
            .header(reqwest::header::ACCEPT, "application/json");
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.map_err(transport_error)?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            return Ok(JsonResponse::error(status));
        }
        let body = response.json::<Value>().await.ok();
        Ok(JsonResponse::new(status, body))
    }
}
