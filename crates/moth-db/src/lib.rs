//! SQLite persistence. Every SQL statement in the app lives under this crate.

pub mod driver;
pub mod repositories;
pub mod schema;

// Re-exports are added by milestone 1 task B as the real types land.
