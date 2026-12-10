//! Hugging Face repository references: URL parsing and canonical URL builders.
//!
//! The parser is deliberately strict. Repository URLs arrive from the user, the
//! browser extension and the agent API, so every segment is validated before it
//! can be used to build an API or download URL.

use moth_core::{EngineError, ErrorCode};
use serde::{Deserialize, Serialize};
use url::Url;

/// Whether a reference points at a model or a dataset repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RepoKind {
    Model,
    Dataset,
}

/// A parsed Hugging Face repository URL.
///
/// `tree_path` is the folder inside the repository (empty for the root) and
/// `source_url` is the normalised URL the user supplied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoRef {
    pub kind: RepoKind,
    pub owner: String,
    pub repo: String,
    pub revision: String,
    pub tree_path: String,
    pub source_url: String,
}

/// Characters allowed in an owner, repo, revision or path segment.
///
/// Mirrors the TypeScript `SAFE_SEGMENT` rule: a conservative allow-list that
/// cannot smuggle a separator, a query or a percent-escape through.
pub fn is_safe_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'.' | b'_'
                        | b'~'
                        | b'!'
                        | b'\''
                        | b'('
                        | b')'
                        | b'*'
                        | b'+'
                        | b','
                        | b';'
                        | b'='
                        | b'@'
                        | b'-'
                )
        })
}

pub(crate) fn is_hugging_face_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "huggingface.co" || host == "www.huggingface.co"
}

/// True when a raw path segment is a dot segment once `%2e` escapes are read as
/// dots. The URL parser removes those segments during normalisation, so they
/// must be rejected in the raw text first.
fn is_dot_segment(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    let mut dots = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'.' {
            dots += 1;
            index += 1;
        } else if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && bytes[index + 1].eq_ignore_ascii_case(&b'2')
            && bytes[index + 2].eq_ignore_ascii_case(&b'e')
        {
            dots += 1;
            index += 3;
        } else {
            return false;
        }
    }
    dots == 1 || dots == 2
}

fn raw_path_has_traversal(raw: &str) -> bool {
    let path = raw.split(['?', '#']).next().unwrap_or(raw);
    // Backslashes are separators to the URL parser for http(s) URLs, so treat
    // them as separators here too.
    path.split(['/', '\\']).any(is_dot_segment)
}

/// Parses `/owner/repo`, `/datasets/owner/repo`, `/models/owner/repo` and
/// `tree`/`resolve`/`blob` URLs into a repository reference.
///
/// Returns `None` for anything that is not a plain http(s) Hugging Face URL, or
/// whose path contains an unsafe or traversal segment.
pub fn parse_repo_url(raw: &str) -> Option<RepoRef> {
    if raw_path_has_traversal(raw) {
        return None;
    }
    let url = Url::parse(raw.trim()).ok()?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return None;
    }
    if !is_hugging_face_host(url.host_str()?) {
        return None;
    }

    let segments: Vec<&str> = url
        .path_segments()?
        .filter(|part| !part.is_empty())
        .collect();
    let mut kind = RepoKind::Model;
    let mut cursor = 0usize;
    match segments.first().copied() {
        Some("datasets") => {
            kind = RepoKind::Dataset;
            cursor = 1;
        }
        Some("models") => cursor = 1,
        _ => {}
    }

    let owner = *segments.get(cursor)?;
    let repo = *segments.get(cursor + 1)?;
    if !is_safe_segment(owner) || !is_safe_segment(repo) {
        return None;
    }

    let mut revision = "main".to_string();
    let mut tree_path = String::new();
    if let Some(marker) = segments.get(cursor + 2) {
        if matches!(*marker, "tree" | "resolve" | "blob") {
            if let Some(supplied) = segments.get(cursor + 3) {
                if !is_safe_segment(supplied) {
                    return None;
                }
                revision = (*supplied).to_string();
            }
            tree_path = segments.get(cursor + 4..).unwrap_or(&[]).join("/");
        }
    }
    if !is_safe_segment(&revision) {
        return None;
    }
    if !tree_path.is_empty()
        && tree_path
            .split('/')
            .any(|part| part == "." || part == ".." || !is_safe_segment(part))
    {
        return None;
    }

    Some(RepoRef {
        kind,
        owner: owner.to_string(),
        repo: repo.to_string(),
        revision,
        tree_path,
        source_url: url.to_string(),
    })
}

/// Percent-encodes a value like JavaScript's `encodeURIComponent`.
pub(crate) fn encode_component(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(value.len());
    for &byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            )
        {
            encoded.push(byte as char);
        } else {
            encoded.push('%');
            encoded.push(HEX[(byte >> 4) as usize] as char);
            encoded.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    encoded
}

fn repo_root(repo: &RepoRef) -> String {
    format!(
        "https://huggingface.co/{}{}/{}",
        if repo.kind == RepoKind::Dataset {
            "datasets/"
        } else {
            ""
        },
        repo.owner,
        repo.repo
    )
}

/// Canonical repository URL for the parsed revision and folder.
pub fn repo_url(repo: &RepoRef) -> String {
    let base = repo_root(repo);
    if repo.tree_path.is_empty() {
        format!("{base}/tree/{}", encode_component(&repo.revision))
    } else {
        let path = repo
            .tree_path
            .split('/')
            .map(encode_component)
            .collect::<Vec<_>>()
            .join("/");
        format!("{base}/tree/{}/{path}", encode_component(&repo.revision))
    }
}

/// Canonical file resolve URL pinned to the repository revision.
///
/// This is never a signed CDN URL: the revision stays in the URL so a resumed
/// download cannot silently move to different bytes.
pub fn file_url(repo: &RepoRef, path: &str) -> Result<String, EngineError> {
    let parts = path
        .split('/')
        .filter(|part| !part.is_empty())
        .map(encode_component)
        .collect::<Vec<_>>();
    if parts.is_empty() {
        return Err(EngineError::new(
            ErrorCode::PreconditionFailed,
            "A Hugging Face file path is required",
        ));
    }
    Ok(format!(
        "{}/resolve/{}/{}",
        repo_root(repo),
        encode_component(&repo.revision),
        parts.join("/")
    ))
}

/// Base URL of the Hugging Face API for a repository.
pub fn api_base(repo: &RepoRef) -> String {
    format!(
        "https://huggingface.co/api/{}/{}/{}",
        if repo.kind == RepoKind::Dataset {
            "datasets"
        } else {
            "models"
        },
        repo.owner,
        repo.repo
    )
}
