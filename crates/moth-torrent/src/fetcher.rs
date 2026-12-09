//! Fetching remote `.torrent` metainfo.
//!
//! The engine never fetches a `.torrent` URL itself; callers inject a
//! [`MetainfoFetcher`]. [`MothNetFetcher`] wires the app's redirect-safe HTTP
//! client in and enforces the 8 MiB bound while streaming, so a hostile server
//! cannot make Moth buffer an unbounded body.

use std::future::Future;
use std::pin::Pin;

use moth_net::FileRequest;

use crate::error::TorrentError;
use crate::metainfo::MAX_METAINFO_BYTES;

/// Boxed future returned by [`MetainfoFetcher::fetch`].
pub type FetchFuture<'a> = Pin<Box<dyn Future<Output = Result<Vec<u8>, TorrentError>> + Send + 'a>>;

/// Injected transport for remote `.torrent` downloads.
pub trait MetainfoFetcher: Send + Sync {
    fn fetch(&self, url: &str) -> FetchFuture<'_>;
}

/// Default fetcher backed by [`moth_net::open_file`].
#[derive(Clone, Copy, Debug, Default)]
pub struct MothNetFetcher;

impl MetainfoFetcher for MothNetFetcher {
    fn fetch(&self, url: &str) -> FetchFuture<'_> {
        let url = url.to_owned();
        Box::pin(async move {
            let response = moth_net::open_file(FileRequest::new(url))
                .await
                .map_err(|error| TorrentError::Fetch(error.to_string()))?;
            if response.content_length > MAX_METAINFO_BYTES as u64 {
                return Err(TorrentError::MetainfoTooLarge(MAX_METAINFO_BYTES));
            }
            let expected = response.content_length;
            let mut body = response.body;
            let mut bytes = Vec::with_capacity(expected.min(MAX_METAINFO_BYTES as u64) as usize);
            while let Some(chunk) = body.next_chunk().await {
                let chunk = chunk.map_err(|error| TorrentError::Fetch(error.to_string()))?;
                if bytes.len().saturating_add(chunk.len()) > MAX_METAINFO_BYTES {
                    return Err(TorrentError::MetainfoTooLarge(MAX_METAINFO_BYTES));
                }
                bytes.extend_from_slice(&chunk);
            }
            if bytes.is_empty() || (expected > 0 && bytes.len() as u64 != expected) {
                return Err(TorrentError::Fetch(
                    "the remote .torrent file was empty or incomplete".into(),
                ));
            }
            Ok(bytes)
        })
    }
}
