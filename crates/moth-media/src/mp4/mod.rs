//! MP4/MOV (ISO base media file format) tag support.

pub mod boxes;
pub mod read;
pub mod write;

pub use boxes::{BoxType, Mp4Box, child_boxes, find_box, read_box};
pub use read::{parse_ilst, parse_mp4};
pub use write::{build_ilst, build_tagged_mp4};
