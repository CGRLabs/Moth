//! Batch download request construction.
//!
//! Requests are canonical, revision-pinned resolve URLs. The LFS OID becomes a
//! SHA-256 expectation, so the transfer engine can verify the bytes it receives
//! against provider metadata rather than trusting the CDN.

use std::collections::{BTreeMap, HashMap};

use moth_core::{AddDownloadRequest, ChecksumAlgorithm, EngineError, ErrorCode};

use crate::file::RepoFile;
use crate::inspect::Inspection;
use crate::reference::{file_url, repo_url};

/// Builds one [`AddDownloadRequest`] per selected path.
///
/// Every path must have been present in the inspected folder; anything else is
/// a caller error rather than a silently skipped download.
pub fn hugging_face_download_requests<S: AsRef<str>>(
    inspection: &Inspection,
    paths: &[S],
) -> Result<Vec<AddDownloadRequest>, EngineError> {
    let known = inspection
        .files
        .iter()
        .map(|file| (file.path.as_str(), file))
        .collect::<HashMap<&str, &RepoFile>>();
    let referer = repo_url(&inspection.repo_ref);
    let mut requests = Vec::with_capacity(paths.len());
    for path in paths {
        let path = path.as_ref();
        let Some(file) = known.get(path) else {
            return Err(EngineError::new(
                ErrorCode::PreconditionFailed,
                format!("Unknown Hugging Face file: {path}"),
            ));
        };
        let mut headers = BTreeMap::new();
        headers.insert("Referer".to_string(), referer.clone());
        requests.push(AddDownloadRequest {
            url: file_url(&inspection.repo_ref, &file.path)?,
            filename: Some(file.name.clone()),
            headers,
            expected_checksum: file.lfs_oid.clone(),
            checksum_algorithm: file.lfs_oid.as_ref().map(|_| ChecksumAlgorithm::Sha256),
            ..AddDownloadRequest::default()
        });
    }
    Ok(requests)
}
