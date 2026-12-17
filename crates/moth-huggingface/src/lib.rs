//! Hugging Face repository metadata: URL parsing, tree inspection, file
//! classification, authentication and batch download requests.
//!
//! Metadata only - this crate never fetches file bytes and never accepts a
//! repository agreement on the user's behalf.

pub mod auth;
pub mod command;
pub mod file;
pub mod inspect;
pub mod reference;
pub mod requests;

pub use auth::{
    HuggingFaceAccessResult, HuggingFaceAuthStatus, HuggingFaceAuthStore, KeyringSecretStore,
    MemorySecretStore, SecretStore, SecretStoreError, StoredAuth,
};
pub use command::{
    HfDownloadCommand, HfDownloadConversion, HfRepoType, hf_download_command_to_job_spec,
    parse_hf_download_command,
};
pub use file::{
    FileStorage, Folder, Preset, RepoFile, Shard, infer_quantization, infer_shard, matches_preset,
};
pub use inspect::{
    Inspection, JsonFetcher, JsonResponse, MAX_ENTRIES, ParsedTree, ReqwestJsonFetcher, inspect,
    metadata_is_gated, parse_tree_entries,
};
pub use reference::{RepoKind, RepoRef, api_base, file_url, parse_repo_url, repo_url};
pub use requests::hugging_face_download_requests;
