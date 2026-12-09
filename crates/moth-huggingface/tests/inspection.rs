//! Offline inspection tests with an injected fetcher. No network is used.

use std::collections::VecDeque;
use std::sync::Mutex;

use moth_core::{ChecksumAlgorithm, EngineError, ErrorCode};
use moth_huggingface::{
    FileStorage, Inspection, JsonFetcher, JsonResponse, MAX_ENTRIES, RepoKind, ReqwestJsonFetcher,
    hugging_face_download_requests, inspect, metadata_is_gated, parse_tree_entries,
};
use serde_json::{Value, json};

#[derive(Default)]
struct FakeFetcher {
    responses: Mutex<VecDeque<JsonResponse>>,
    calls: Mutex<Vec<(String, Option<String>)>>,
}

impl FakeFetcher {
    fn new(responses: Vec<JsonResponse>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<(String, Option<String>)> {
        self.calls.lock().unwrap().clone()
    }
}

impl JsonFetcher for FakeFetcher {
    async fn fetch_json(
        &self,
        url: &str,
        token: Option<&str>,
    ) -> Result<JsonResponse, EngineError> {
        self.calls
            .lock()
            .unwrap()
            .push((url.to_string(), token.map(str::to_string)));
        Ok(self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected JSON fetch"))
    }
}

fn tree_fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/tree.json")).unwrap()
}

async fn inspect_json(
    metadata: JsonResponse,
    tree: JsonResponse,
) -> Result<Inspection, EngineError> {
    inspect_json_at("https://huggingface.co/owner/repo", metadata, tree, None).await
}

async fn inspect_json_at(
    url: &str,
    metadata: JsonResponse,
    tree: JsonResponse,
    token: Option<&str>,
) -> Result<Inspection, EngineError> {
    let fetcher = FakeFetcher::new(vec![metadata, tree]);
    inspect(&fetcher, url, token).await
}

fn find<'a>(inspection: &'a Inspection, path: &str) -> &'a moth_huggingface::RepoFile {
    inspection
        .files
        .iter()
        .find(|file| file.path == path)
        .unwrap_or_else(|| panic!("missing file {path}"))
}

#[tokio::test]
async fn parses_the_tree_fixture() {
    let inspection = inspect_json(
        JsonResponse::ok(json!({ "gated": false })),
        JsonResponse::ok(tree_fixture()),
    )
    .await
    .unwrap();
    assert_eq!(inspection.title, "owner/repo");
    assert_eq!(inspection.repo_ref.kind, RepoKind::Model);
    assert_eq!(inspection.repo_ref.revision, "main");
    assert_eq!(inspection.repo_ref.tree_path, "");
    assert_eq!(inspection.files.len(), 6);
    assert_eq!(inspection.folders.len(), 2);
    assert!(!inspection.truncated);
    assert!(!inspection.gated);
    assert_eq!(
        inspection.total_size,
        512 + 1024 + 4096 + 2048 + 8192 + 7000
    );
    assert!(inspection.fetched_at > 0);
    assert_eq!(inspection.note, None);

    let readme = find(&inspection, "README.md");
    assert_eq!(readme.name, "README.md");
    assert_eq!(readme.extension, "md");
    assert_eq!(readme.storage, FileStorage::Git);
    assert_eq!(readme.lfs_oid, None);
    assert_eq!(readme.xet_hash, None);

    let shard = find(&inspection, "weights/model-00001-of-00002.safetensors");
    assert_eq!(shard.size, 4096);
    assert_eq!(shard.storage, FileStorage::Lfs);
    assert_eq!(
        shard.lfs_oid.as_deref(),
        Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
    );
    assert_eq!(shard.shard.map(|s| (s.index, s.total)), Some((1, 2)));

    let xet = find(&inspection, "weights/Spark-X2.6-4B-Q8_0.gguf");
    assert_eq!(xet.storage, FileStorage::Xet);
    assert_eq!(xet.xet_hash.as_deref(), Some("xet-hash-1"));
    assert_eq!(xet.quantization.as_deref(), Some("Q8_0"));
    assert_eq!(xet.lfs_oid, None);

    // A malformed LFS OID still marks the storage as LFS, but is never exposed
    // as a checksum.
    let parquet = find(&inspection, "data/train.parquet");
    assert_eq!(parquet.storage, FileStorage::Lfs);
    assert_eq!(parquet.lfs_oid, None);

    let folders = inspection
        .folders
        .iter()
        .map(|folder| (folder.path.as_str(), folder.name.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        folders,
        vec![("configs", "configs"), ("weights", "weights")]
    );
}

#[tokio::test]
async fn caps_the_listing_and_marks_it_truncated() {
    let entries = (0..MAX_ENTRIES + 1)
        .map(|index| json!({ "type": "file", "path": format!("file-{index}.bin"), "size": 1 }))
        .collect::<Vec<_>>();
    let inspection = inspect_json(
        JsonResponse::ok(json!({})),
        JsonResponse::ok(Value::Array(entries)),
    )
    .await
    .unwrap();
    assert!(inspection.truncated);
    assert_eq!(inspection.files.len(), MAX_ENTRIES);
    assert_eq!(inspection.total_size, MAX_ENTRIES as u64);
    assert!(inspection.note.as_deref().unwrap().contains("5,000"));
}

#[tokio::test]
async fn skips_malformed_entries() {
    let tree = json!([
        "not an object",
        { "type": "file" },
        { "type": "file", "path": "" },
        { "type": "file", "path": "../evil" },
        { "type": "file", "path": "a/../b" },
        { "type": "file", "path": "a\\b" },
        { "type": "file", "path": "a\u{0}b" },
        { "type": "unknown", "path": "ignored.bin" },
        { "type": "file", "path": "negative.bin", "size": -5 },
        { "type": "file", "path": "string-size.bin", "size": "12" },
        { "type": "file", "path": "fraction.bin", "size": 10.9 },
        { "type": "file", "path": "lfs.bin", "lfs": { "oid": "zzz", "size": 7 } }
    ]);
    let parsed = parse_tree_entries(tree.as_array().unwrap());
    let paths = parsed
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        paths,
        vec!["negative.bin", "string-size.bin", "fraction.bin", "lfs.bin"]
    );
    assert_eq!(parsed.files[0].size, 0);
    assert_eq!(parsed.files[1].size, 0);
    assert_eq!(parsed.files[2].size, 10);
    assert_eq!(parsed.files[3].size, 7);
    assert_eq!(parsed.files[3].storage, FileStorage::Lfs);
    assert_eq!(parsed.files[3].lfs_oid, None);
    assert!(parsed.folders.is_empty());
    assert!(!parsed.truncated);
}

#[test]
fn gated_metadata_accepts_booleans_and_strings() {
    assert!(metadata_is_gated(Some(&json!({ "gated": true }))));
    assert!(metadata_is_gated(Some(&json!({ "gated": "auto" }))));
    assert!(metadata_is_gated(Some(&json!({ "gated": "manual" }))));
    assert!(!metadata_is_gated(Some(&json!({ "gated": false }))));
    assert!(!metadata_is_gated(Some(&json!({ "gated": null }))));
    assert!(!metadata_is_gated(Some(&json!({}))));
    assert!(!metadata_is_gated(None));
}

#[tokio::test]
async fn marks_a_gated_repository_with_a_note() {
    let inspection = inspect_json(
        JsonResponse::ok(json!({ "gated": "auto" })),
        JsonResponse::ok(tree_fixture()),
    )
    .await
    .unwrap();
    assert!(inspection.gated);
    assert!(
        inspection
            .note
            .as_deref()
            .unwrap()
            .contains("Accept the conditions")
    );
}

#[tokio::test]
async fn marks_gated_on_401_and_403() {
    let unauthorized = inspect_json(JsonResponse::error(401), JsonResponse::error(401))
        .await
        .unwrap();
    assert!(unauthorized.gated);

    let forbidden = inspect_json(JsonResponse::ok(json!({})), JsonResponse::error(403))
        .await
        .unwrap();
    assert!(forbidden.gated);
}

#[tokio::test]
async fn reports_a_missing_repository() {
    let error = inspect_json(JsonResponse::error(404), JsonResponse::ok(json!([])))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::PreconditionFailed);
    assert!(error.message.contains("repository not found"));
}

#[tokio::test]
async fn rejects_a_non_hugging_face_url_without_fetching() {
    let fetcher = FakeFetcher::new(vec![]);
    let error = inspect(&fetcher, "https://example.com/a/b", None)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::PreconditionFailed);
    assert!(error.message.contains("Not a Hugging Face"));
    assert!(fetcher.calls().is_empty());
}

#[tokio::test]
async fn requests_the_api_and_the_folder_tree() {
    let fetcher = FakeFetcher::new(vec![
        JsonResponse::ok(json!({})),
        JsonResponse::ok(json!([])),
    ]);
    inspect(
        &fetcher,
        "https://huggingface.co/datasets/a/b/tree/dev/nested/folder",
        None,
    )
    .await
    .unwrap();
    let calls = fetcher.calls();
    assert_eq!(calls[0].0, "https://huggingface.co/api/datasets/a/b");
    assert_eq!(
        calls[1].0,
        "https://huggingface.co/api/datasets/a/b/tree/dev/nested/folder"
    );
}

#[tokio::test]
async fn forwards_the_auth_token_to_every_request() {
    let fetcher = FakeFetcher::new(vec![
        JsonResponse::ok(json!({})),
        JsonResponse::ok(json!([])),
    ]);
    inspect(&fetcher, "https://huggingface.co/a/b", Some("hf_secret"))
        .await
        .unwrap();
    let calls = fetcher.calls();
    assert_eq!(calls.len(), 2);
    assert!(
        calls
            .iter()
            .all(|(_, token)| token.as_deref() == Some("hf_secret"))
    );
}

#[tokio::test]
async fn builds_download_requests_with_checksums() {
    let inspection = inspect_json(
        JsonResponse::ok(json!({ "gated": true })),
        JsonResponse::ok(tree_fixture()),
    )
    .await
    .unwrap();
    let requests = hugging_face_download_requests(
        &inspection,
        &[
            "weights/model-00001-of-00002.safetensors".to_string(),
            "README.md".to_string(),
        ],
    )
    .unwrap();
    assert_eq!(requests.len(), 2);

    let first = &requests[0];
    assert_eq!(
        first.url,
        "https://huggingface.co/owner/repo/resolve/main/weights/model-00001-of-00002.safetensors"
    );
    assert_eq!(
        first.filename.as_deref(),
        Some("model-00001-of-00002.safetensors")
    );
    assert_eq!(
        first.headers.get("Referer").map(String::as_str),
        Some("https://huggingface.co/owner/repo/tree/main")
    );
    assert_eq!(
        first.expected_checksum.as_deref(),
        Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
    );
    assert_eq!(first.checksum_algorithm, Some(ChecksumAlgorithm::Sha256));

    let second = &requests[1];
    assert_eq!(second.expected_checksum, None);
    assert_eq!(second.checksum_algorithm, None);
}

#[tokio::test]
async fn download_requests_for_a_dataset_use_the_dataset_url() {
    let inspection = inspect_json_at(
        "https://huggingface.co/datasets/a/b/tree/dev/data",
        JsonResponse::ok(json!({})),
        JsonResponse::ok(json!([
            { "type": "file", "path": "data/file name.jsonl", "size": 10 }
        ])),
        None,
    )
    .await
    .unwrap();
    let requests = hugging_face_download_requests(&inspection, &["data/file name.jsonl"]).unwrap();
    assert_eq!(
        requests[0].url,
        "https://huggingface.co/datasets/a/b/resolve/dev/data/file%20name.jsonl"
    );
    assert_eq!(
        requests[0].headers.get("Referer").map(String::as_str),
        Some("https://huggingface.co/datasets/a/b/tree/dev/data")
    );
}

#[tokio::test]
async fn rejects_paths_that_were_not_inspected() {
    let inspection = inspect_json(
        JsonResponse::ok(json!({})),
        JsonResponse::ok(tree_fixture()),
    )
    .await
    .unwrap();
    let error =
        hugging_face_download_requests(&inspection, &["other.bin".to_string()]).unwrap_err();
    assert_eq!(error.code, ErrorCode::PreconditionFailed);
    assert!(error.message.contains("Unknown Hugging Face file"));
}

#[tokio::test]
async fn serializes_the_typescript_ipc_shape() {
    let inspection = inspect_json(
        JsonResponse::ok(json!({})),
        JsonResponse::ok(tree_fixture()),
    )
    .await
    .unwrap();
    let value = serde_json::to_value(&inspection).unwrap();
    assert_eq!(value["ref"]["kind"], "model");
    assert_eq!(value["ref"]["treePath"], "");
    assert_eq!(
        value["ref"]["sourceUrl"],
        "https://huggingface.co/owner/repo"
    );
    assert_eq!(value["title"], "owner/repo");
    assert!(value["totalSize"].is_number());
    assert!(value["fetchedAt"].is_number());
    assert_eq!(value["files"][0]["lfsOid"], Value::Null);
    assert_eq!(value["files"][0]["storage"], "git");
    assert_eq!(
        serde_json::from_value::<Inspection>(value).unwrap(),
        inspection
    );
}

#[test]
fn reqwest_fetcher_constructs() {
    assert!(ReqwestJsonFetcher::new().is_ok());
}
