//! Authenticated loopback endpoints for browser handoff and local agent control.
//!
//! The server binds `127.0.0.1` only and requires the pairing token on every
//! request except CORS preflight and the extension-only pairing endpoint. It
//! validates browser requests before handing them to the download engine, and
//! every response that carries a download strips private headers and redacts
//! credentials embedded in URLs.

pub mod extension_install;
mod redact;
mod server;
mod token;
mod validate;
pub mod watcher;

pub use redact::{public_download, redact_url};
pub use server::{DEFAULT_INGEST_PORT, IngestConfig, IngestHandle, start_ingest_server};
pub use token::{ensure_token, generate_token};
