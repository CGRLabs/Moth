//! HTTP transport for range-based downloading.
//!
//! Three behaviours are load-bearing and must survive the port:
//! range-response validation, `If-Range` preconditions, and manual redirects
//! that strip credentials when the origin changes.

pub mod http_client;

// Re-exports are added by milestone 1 task C as the real API lands.
