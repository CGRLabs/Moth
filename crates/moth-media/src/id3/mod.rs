//! ID3v2 and ID3v1 tag support.

pub mod frame;
pub mod read;
pub mod write;

pub use frame::{
    Frame, LATIN1, UTF16_BE, UTF16_BOM, UTF8, decode_text, encode_syncsafe, encode_text,
    encode_uint24, read_syncsafe, read_uint24, read_uint32,
};
pub use read::{Id3Header, parse_id3v1, parse_id3v2, read_header};
pub use write::{build_id3v2_tag, build_id3v2_tag_preserving, strip_id3v2};
