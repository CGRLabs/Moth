//! Moth domain model, errors and pure transfer logic.
//!
//! Nothing in this crate performs I/O. That is deliberate: chunk planning,
//! rate limiting and range arithmetic are the parts that must be exhaustively
//! testable without a disk, a socket or a clock.

pub mod backoff;
pub mod bytes;
pub mod error;
pub mod if_range;
pub mod planner;
pub mod rate_limiter;
pub mod types;

pub use error::{EngineError, is_canceled};
pub use types::*;
