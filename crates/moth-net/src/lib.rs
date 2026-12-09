//! HTTP transport for range-based downloading.
//!
//! Three behaviours are load-bearing and must survive the port:
//! range-response validation, `If-Range` preconditions, and manual redirects
//! that strip credentials when the origin changes.

pub mod http_client;

pub use http_client::{
    BodyStream, CancelToken, ClientOptions, FileRequest, Header, HeaderValue, HttpClient,
    RangeRequest, RangeResponse, ResponseHeaders, open_file, open_range, probe, probe_range,
};
