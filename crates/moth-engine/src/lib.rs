//! The download engine: one task per transfer, crash recovery, and the queue.

pub mod checksum;
pub mod engine;
pub mod recovery;
pub mod task;
pub mod writer;

// Re-exports are added by milestone 2 as the real types land.
