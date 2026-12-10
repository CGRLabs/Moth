//! Offline authentication tests with an injected fetcher and the in-memory
//! secret store. The real OS vault is never touched.

use std::collections::VecDeque;
use std::sync::Mutex;

use moth_core::{EngineError, ErrorCode};
use moth_huggingface::{
    HuggingFaceAuthStatus, HuggingFaceAuthStore, JsonFetcher, JsonResponse, MemorySecretStore,
};
use serde_json::{Value, json};

const TOKEN: &str = "hf_abcdefghijklmnopqrstuvwxyz0123456789";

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

fn whoami() -> JsonResponse {
    JsonResponse::ok(json!({
        "name": "moth-user",
        "type": "user",
        "auth": { "accessToken": { "role": "read" } }
    }))
}

async fn connected(memory: MemorySecretStore) -> HuggingFaceAuthStore<MemorySecretStore> {
    let store = HuggingFaceAuthStore::new(memory);
    let fetcher = FakeFetcher::new(vec![whoami()]);
    store.connect(TOKEN, &fetcher).await.unwrap();
    store
}

#[tokio::test]
async fn connect_validates_and_stores_the_token() {
    let memory = MemorySecretStore::new();
    let store = HuggingFaceAuthStore::new(memory.clone());
    let fetcher = FakeFetcher::new(vec![whoami()]);

    let status = store.connect(TOKEN, &fetcher).await.unwrap();
    assert!(status.connected);
    assert_eq!(status.username.as_deref(), Some("moth-user"));
    assert_eq!(status.token_type.as_deref(), Some("read"));
    assert!(status.validated_at.unwrap() > 0);
    assert!(status.persisted);
    assert_eq!(status.message, None);
    assert_eq!(store.get_token().as_deref(), Some(TOKEN));

    let saved = memory.saved().expect("token was stored");
    assert_eq!(saved.token(), TOKEN);
    assert_eq!(saved.username(), Some("moth-user"));
    assert_eq!(saved.token_type(), Some("read"));

    let calls = fetcher.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "https://huggingface.co/api/whoami-v2");
    assert_eq!(calls[0].1.as_deref(), Some(TOKEN));
}

#[tokio::test]
async fn invalid_token_is_rejected_and_not_stored() {
    let memory = MemorySecretStore::new();
    let store = HuggingFaceAuthStore::new(memory.clone());
    let fetcher = FakeFetcher::new(vec![JsonResponse::error(401)]);

    let error = store.connect(TOKEN, &fetcher).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::PreconditionFailed);
    assert!(error.message.contains("rejected"));
    assert_eq!(store.get_token(), None);
    assert!(!store.status().connected);
    assert!(memory.saved().is_none());
}

#[tokio::test]
async fn malformed_token_is_rejected_without_a_request() {
    let store = HuggingFaceAuthStore::new(MemorySecretStore::new());
    let fetcher = FakeFetcher::default();

    for token in ["", "short", "has whitespace in it"] {
        let error = store.connect(token, &fetcher).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::PreconditionFailed);
    }
    assert!(fetcher.calls().is_empty());
}

#[tokio::test]
async fn token_without_an_account_name_is_rejected() {
    let memory = MemorySecretStore::new();
    let store = HuggingFaceAuthStore::new(memory.clone());
    let fetcher = FakeFetcher::new(vec![JsonResponse::ok(json!({ "type": "user" }))]);

    let error = store.connect(TOKEN, &fetcher).await.unwrap_err();
    assert!(error.message.contains("no account name"));
    assert!(memory.saved().is_none());
}

#[tokio::test]
async fn token_type_falls_back_to_the_account_type_then_unknown() {
    let memory = MemorySecretStore::new();
    let store = HuggingFaceAuthStore::new(memory);
    let fetcher = FakeFetcher::new(vec![
        JsonResponse::ok(json!({ "preferred_username": "a", "type": "org" })),
        JsonResponse::ok(json!({ "user": "b" })),
    ]);

    let status = store.connect(TOKEN, &fetcher).await.unwrap();
    assert_eq!(status.username.as_deref(), Some("a"));
    assert_eq!(status.token_type.as_deref(), Some("org"));

    let status = store.connect(TOKEN, &fetcher).await.unwrap();
    assert_eq!(status.username.as_deref(), Some("b"));
    assert_eq!(status.token_type.as_deref(), Some("unknown"));
}

#[tokio::test]
async fn disconnect_clears_memory_and_the_vault() {
    let memory = MemorySecretStore::new();
    let store = connected(memory.clone()).await;

    let status = store.disconnect();
    assert!(!status.connected);
    assert_eq!(status.username, None);
    assert_eq!(status.token_type, None);
    assert_eq!(status.validated_at, None);
    assert!(!status.persisted);
    assert_eq!(store.get_token(), None);
    assert!(memory.saved().is_none());
}

#[tokio::test]
async fn an_unavailable_vault_leaves_the_token_memory_only() {
    let store = HuggingFaceAuthStore::new(MemorySecretStore::unavailable());
    let fetcher = FakeFetcher::new(vec![whoami()]);

    let status = store.connect(TOKEN, &fetcher).await.unwrap();
    assert!(status.connected);
    assert!(!status.persisted);
    assert!(status.message.unwrap().contains("session only"));
    assert_eq!(store.get_token().as_deref(), Some(TOKEN));
}

#[tokio::test]
async fn load_restores_a_persisted_token() {
    let memory = MemorySecretStore::new();
    connected(memory.clone()).await;

    let restored = HuggingFaceAuthStore::new(memory);
    let status = restored.load();
    assert!(status.connected);
    assert_eq!(status.username.as_deref(), Some("moth-user"));
    assert_eq!(status.token_type.as_deref(), Some("read"));
    assert!(status.validated_at.is_some());
    assert!(status.persisted);
    assert_eq!(status.message, None);
    assert_eq!(restored.get_token().as_deref(), Some(TOKEN));
}

#[test]
fn load_from_an_unavailable_vault_stays_disconnected() {
    let store = HuggingFaceAuthStore::new(MemorySecretStore::unavailable());
    let status = store.load();
    assert!(!status.connected);
    assert!(!status.persisted);
    assert_eq!(store.get_token(), None);
}

#[tokio::test]
async fn auth_headers_are_only_sent_to_hugging_face_hosts() {
    let store = connected(MemorySecretStore::new()).await;

    let expected = format!("Bearer {TOKEN}");
    for url in [
        "https://huggingface.co/api/models/owner/repo",
        "https://www.huggingface.co/api/models/owner/repo",
        "https://HuggingFace.co./api/models/owner/repo",
    ] {
        let headers = store
            .auth_headers(url)
            .unwrap_or_else(|| panic!("no headers for {url}"));
        assert_eq!(
            headers.get("Authorization").map(String::as_str),
            Some(expected.as_str()),
            "{url}"
        );
    }

    for url in [
        "https://huggingface.co.evil.example/file",
        "https://evil.example/huggingface.co/file",
        "https://cdn-lfs.huggingface.co/file",
        "https://huggingface.co@evil.example/file",
        "https://evilhuggingface.co/file",
        "ftp://huggingface.co/file",
        "not a url",
    ] {
        assert!(
            store.auth_headers(url).is_none(),
            "unexpected auth for {url}"
        );
    }
}

#[test]
fn auth_headers_are_empty_when_disconnected() {
    let store = HuggingFaceAuthStore::new(MemorySecretStore::new());
    assert!(
        store
            .auth_headers("https://huggingface.co/api/models/a/b")
            .is_none()
    );
}

#[tokio::test]
async fn the_token_never_appears_in_debug_output_or_status_json() {
    let memory = MemorySecretStore::new();
    let store = HuggingFaceAuthStore::new(memory.clone());
    let fetcher = FakeFetcher::new(vec![whoami()]);
    let status = store.connect(TOKEN, &fetcher).await.unwrap();

    let status_json = serde_json::to_string(&status).unwrap();
    assert!(!status_json.contains(TOKEN));
    assert!(!format!("{status:?}").contains(TOKEN));
    assert!(!format!("{store:?}").contains(TOKEN));
    assert!(!format!("{:?}", memory.saved().unwrap()).contains(TOKEN));
}

#[tokio::test]
async fn check_access_probes_the_repository_metadata() {
    let store = connected(MemorySecretStore::new()).await;
    let fetcher = FakeFetcher::new(vec![JsonResponse::ok(json!({ "id": "owner/repo" }))]);

    let result = store
        .check_access("https://huggingface.co/owner/repo", &fetcher)
        .await;
    assert!(result.allowed);
    let calls = fetcher.calls();
    assert_eq!(calls[0].0, "https://huggingface.co/api/models/owner/repo");
    assert_eq!(calls[0].1.as_deref(), Some(TOKEN));
}

#[tokio::test]
async fn check_access_reports_gated_and_missing_repositories() {
    let store = connected(MemorySecretStore::new()).await;

    for (response, expected) in [
        (JsonResponse::error(401), "requires"),
        (JsonResponse::error(403), "denied"),
        (JsonResponse::error(404), "not found"),
        (JsonResponse::error(500), "HTTP 500"),
    ] {
        let fetcher = FakeFetcher::new(vec![response]);
        let result = store
            .check_access("https://huggingface.co/owner/repo", &fetcher)
            .await;
        assert!(!result.allowed);
        assert!(
            result.message.contains(expected),
            "{} missing {expected}",
            result.message
        );
    }
}

#[tokio::test]
async fn check_access_uses_the_dataset_endpoint_and_rejects_other_hosts() {
    let store = HuggingFaceAuthStore::new(MemorySecretStore::new());
    let fetcher = FakeFetcher::new(vec![JsonResponse::ok(json!({}))]);

    let result = store
        .check_access("https://huggingface.co/datasets/owner/repo", &fetcher)
        .await;
    assert!(result.allowed);
    let calls = fetcher.calls();
    assert_eq!(calls[0].0, "https://huggingface.co/api/datasets/owner/repo");
    assert_eq!(calls[0].1, None);

    let fetcher = FakeFetcher::default();
    let result = store
        .check_access("https://example.com/owner/repo", &fetcher)
        .await;
    assert!(!result.allowed);
    assert!(fetcher.calls().is_empty());
}

#[test]
fn status_serializes_with_camel_case_fields() {
    let status = HuggingFaceAuthStatus {
        connected: false,
        username: None,
        token_type: None,
        validated_at: None,
        persisted: false,
        message: None,
    };
    let value = serde_json::to_value(&status).unwrap();
    assert_eq!(value["tokenType"], Value::Null);
    assert_eq!(value["validatedAt"], Value::Null);
    assert_eq!(value["persisted"], false);
    assert_eq!(value["connected"], false);
}
