//! Embeddable BitTorrent engine.
//!
//! A [`TorrentEngine`] owns one librqbit session (DHT, listeners, trackers,
//! persistence) and hands out [`TorrentHandle`]s. It is `Send + Sync` and can
//! be shared across the app's async engine.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use librqbit::api::TorrentIdOrHash;
use librqbit::limits::LimitsConfig;
use librqbit::{
    AddTorrent, AddTorrentOptions as RqbitAddOptions, AddTorrentResponse, DhtSessionConfig,
    ListenerMode, ListenerOptions, Session, SessionOptions,
};
use tracing::{debug, info};
use url::Url;

use crate::error::TorrentError;
use crate::fetcher::{MetainfoFetcher, MothNetFetcher};
use crate::handle::TorrentHandle;
use crate::limits::limit_from_bytes_per_second;
use crate::magnet::parse_magnet;
use crate::metainfo::{
    MAX_METAINFO_BYTES, TorrentMetainfo, check_metainfo_len, parse_metainfo,
    validate_file_selection,
};
use crate::paths::{ensure_contained, resolve_within};

/// Engine-wide configuration.
#[derive(Clone, Debug)]
pub struct TorrentEngineConfig {
    /// Root folder for torrent output and the default storage location.
    pub download_dir: PathBuf,
    /// Managed sidecar folder for staged `.torrent` files. `None` disables
    /// metainfo persistence.
    pub metainfo_dir: Option<PathBuf>,
    /// TCP listen port. `None` disables the listener (useful for tests).
    pub listen_port: Option<u16>,
    pub enable_dht: bool,
    pub enable_trackers: bool,
    pub ipv4_only: bool,
    /// Default per-session peer cap.
    pub peer_limit: Option<usize>,
    /// Session-wide download cap in bytes/s. `None`/0 is unlimited.
    pub download_limit: Option<u64>,
    /// Session-wide upload cap in bytes/s. `None`/0 is unlimited.
    pub upload_limit: Option<u64>,
}

impl TorrentEngineConfig {
    pub fn new(download_dir: impl Into<PathBuf>) -> Self {
        Self {
            download_dir: download_dir.into(),
            metainfo_dir: None,
            listen_port: None,
            enable_dht: true,
            enable_trackers: true,
            ipv4_only: false,
            peer_limit: None,
            download_limit: None,
            upload_limit: None,
        }
    }
}

/// Where a torrent comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TorrentSource {
    Magnet(String),
    TorrentFileBytes(Vec<u8>),
    TorrentFileUrl(String),
}

impl TorrentSource {
    /// Whether this source needs a [`MetainfoFetcher`] to be added.
    pub fn needs_fetcher(&self) -> bool {
        matches!(self, Self::TorrentFileUrl(_))
    }
}

/// Options applied when a torrent is added.
#[derive(Clone, Debug, Default)]
pub struct AddTorrentOptions {
    /// Stable app download id. When set and the engine has a `metainfo_dir`,
    /// metainfo is staged in the managed sidecar (`<id>.torrent`).
    pub download_id: Option<String>,
    /// File indexes to download. `None` selects every file. Validated against
    /// the torrent's real file list.
    pub files: Option<Vec<usize>>,
    /// Per-torrent download cap in bytes/s. `None`/0 is unlimited, otherwise
    /// at least 1 KiB/s. Applied when the torrent is added.
    pub download_limit: Option<u64>,
    /// Per-torrent upload cap in bytes/s. Same rules as `download_limit`.
    pub upload_limit: Option<u64>,
    /// Add without starting the transfer.
    pub paused: bool,
    /// Sub-folder under the engine download directory. Must stay contained.
    pub sub_folder: Option<String>,
    /// Allow writing over existing files (required to resume).
    pub overwrite: bool,
    /// Per-torrent peer cap, overriding the engine default.
    pub peer_limit: Option<usize>,
}

/// A BitTorrent engine backed by librqbit.
#[derive(Clone)]
pub struct TorrentEngine {
    session: Arc<Session>,
    download_dir: PathBuf,
    metainfo_dir: Option<PathBuf>,
    fetcher: Arc<dyn MetainfoFetcher>,
    peer_limit: Option<usize>,
}

impl TorrentEngine {
    /// Start an engine with the default [`MothNetFetcher`].
    pub async fn new(config: TorrentEngineConfig) -> Result<Self, TorrentError> {
        Self::with_fetcher(config, Arc::new(MothNetFetcher)).await
    }

    /// Start an engine with an injected metainfo fetcher.
    pub async fn with_fetcher(
        config: TorrentEngineConfig,
        fetcher: Arc<dyn MetainfoFetcher>,
    ) -> Result<Self, TorrentError> {
        if config.download_dir.as_os_str().is_empty() {
            return Err(TorrentError::InvalidSource(
                "download directory must not be empty".into(),
            ));
        }
        std::fs::create_dir_all(&config.download_dir)?;
        if let Some(dir) = &config.metainfo_dir {
            std::fs::create_dir_all(dir)?;
        }
        let download_dir = absolute(&config.download_dir)?;
        let metainfo_dir = match &config.metainfo_dir {
            Some(dir) => Some(absolute(dir)?),
            None => None,
        };

        let options = SessionOptions {
            dht: config.enable_dht.then(|| DhtSessionConfig {
                // No hidden writes into the user profile; DHT state is
                // in-memory for the lifetime of the engine.
                persistence: None,
                ..Default::default()
            }),
            disable_trackers: !config.enable_trackers,
            listen: config.listen_port.map(|port| ListenerOptions {
                mode: ListenerMode::TcpOnly,
                listen_addr: SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port),
                ipv4_only: config.ipv4_only,
                ..Default::default()
            }),
            ipv4_only: config.ipv4_only,
            peer_limit: config.peer_limit,
            ratelimits: LimitsConfig {
                download_bps: limit_from_bytes_per_second(config.download_limit, "download")?,
                upload_bps: limit_from_bytes_per_second(config.upload_limit, "upload")?,
            },
            client_name_and_version: Some(format!("MothDownloader/{}", env!("CARGO_PKG_VERSION"))),
            ..Default::default()
        };

        let session = Session::new_with_opts(download_dir.clone(), options)
            .await
            .map_err(|error| {
                TorrentError::Engine(format!("could not start torrent session: {error:#}"))
            })?;

        Ok(Self {
            session,
            download_dir,
            metainfo_dir,
            fetcher,
            peer_limit: config.peer_limit,
        })
    }

    /// Root output folder.
    pub fn download_dir(&self) -> &Path {
        &self.download_dir
    }

    /// Port peers can connect to, when a listener is enabled.
    pub fn listen_port(&self) -> Option<u16> {
        self.session.announce_port()
    }

    /// Add a torrent and wait until its metadata and existing files are
    /// checked. The transfer starts unless [`AddTorrentOptions::paused`] is set.
    pub async fn add(
        &self,
        source: TorrentSource,
        options: AddTorrentOptions,
    ) -> Result<TorrentHandle, TorrentError> {
        let mut metainfo_bytes: Option<Vec<u8>> = None;
        let mut metainfo: Option<TorrentMetainfo> = None;
        let mut magnet_uri: Option<String> = None;

        match source {
            TorrentSource::Magnet(uri) => {
                let magnet = parse_magnet(&uri)?;
                if !magnet.is_supported_by_engine() {
                    return Err(TorrentError::UnsupportedMagnetV2);
                }
                magnet_uri = Some(magnet.uri);
            }
            TorrentSource::TorrentFileBytes(bytes) => {
                check_metainfo_len(&bytes)?;
                metainfo = Some(parse_metainfo(&bytes)?);
                metainfo_bytes = Some(bytes);
            }
            TorrentSource::TorrentFileUrl(url) => {
                validate_torrent_url(&url)?;
                let bytes = self.fetcher.fetch(&url).await?;
                check_metainfo_len(&bytes)?;
                metainfo = Some(parse_metainfo(&bytes)?);
                metainfo_bytes = Some(bytes);
            }
        }

        // Reject a saved selection that does not match the real file list
        // instead of silently changing it.
        if let (Some(meta), Some(files)) = (&metainfo, &options.files) {
            validate_file_selection(&meta.files, files)?;
        }

        // Stage untrusted metainfo inside the managed sidecar before adding.
        if let (Some(id), Some(bytes)) = (&options.download_id, &metainfo_bytes)
            && self.metainfo_dir.is_some()
        {
            self.store_metainfo(id, bytes)?;
        }

        let sub_folder = self.prepare_sub_folder(options.sub_folder.as_deref())?;
        let download_bps = limit_from_bytes_per_second(options.download_limit, "download")?;
        let upload_bps = limit_from_bytes_per_second(options.upload_limit, "upload")?;

        let add = match (&magnet_uri, &metainfo_bytes) {
            (Some(uri), _) => AddTorrent::from_url(uri.clone()),
            (None, Some(bytes)) => AddTorrent::from_bytes(bytes.clone()),
            (None, None) => {
                return Err(TorrentError::InvalidSource(
                    "no torrent source was resolved".into(),
                ));
            }
        };

        let response = self
            .session
            .add_torrent(
                add,
                Some(RqbitAddOptions {
                    // Always add paused, like the original app, then apply the
                    // selection and start explicitly.
                    paused: true,
                    only_files: options.files.clone(),
                    overwrite: options.overwrite,
                    sub_folder,
                    ratelimits: LimitsConfig {
                        download_bps,
                        upload_bps,
                    },
                    peer_limit: options.peer_limit.or(self.peer_limit),
                    ..Default::default()
                }),
            )
            .await
            .map_err(|error| TorrentError::Engine(format!("{error:#}")))?;

        let torrent = match response {
            AddTorrentResponse::Added(_, torrent)
            | AddTorrentResponse::AlreadyManaged(_, torrent) => torrent,
            AddTorrentResponse::ListOnly(_) => {
                return Err(TorrentError::Engine(
                    "engine returned a listing instead of a torrent".into(),
                ));
            }
        };

        torrent.wait_until_initialized().await.map_err(|error| {
            TorrentError::Engine(format!("torrent failed to initialize: {error:#}"))
        })?;

        // The real file list is authoritative. Apply the selection through
        // update_only_files so the engine's own validation runs too.
        if let Some(files) = &options.files {
            let entries = self.file_entries(&torrent)?;
            validate_file_selection(&entries, files)?;
            let selected: HashSet<usize> = files.iter().copied().collect();
            self.session
                .update_only_files(&torrent, &selected)
                .await
                .map_err(|error| TorrentError::Engine(format!("{error:#}")))?;
        }

        // A magnet's metainfo only exists after resolution; stage it now so
        // retries do not depend on the swarm.
        if magnet_uri.is_some()
            && self.metainfo_dir.is_some()
            && let Some(id) = &options.download_id
            && let Ok(bytes) = torrent.with_metadata(|metadata| metadata.torrent_bytes.clone())
        {
            self.store_metainfo(id, &bytes)?;
        }

        let handle = TorrentHandle::new(self.session.clone(), torrent);
        if !options.paused {
            handle.resume().await?;
        }
        Ok(handle)
    }

    /// Look up a torrent by session id.
    pub fn get(&self, id: usize) -> Option<TorrentHandle> {
        self.session
            .get(TorrentIdOrHash::Id(id))
            .map(|torrent| TorrentHandle::new(self.session.clone(), torrent))
    }

    /// Change session-wide speed caps while the engine runs.
    ///
    /// Per-torrent caps are fixed when the torrent is added; these apply to
    /// every torrent in the session.
    pub fn set_global_limits(
        &self,
        download_limit: Option<u64>,
        upload_limit: Option<u64>,
    ) -> Result<(), TorrentError> {
        self.session
            .ratelimits
            .set_download_bps(limit_from_bytes_per_second(download_limit, "download")?);
        self.session
            .ratelimits
            .set_upload_bps(limit_from_bytes_per_second(upload_limit, "upload")?);
        Ok(())
    }

    /// Stop the session and all torrent activity.
    pub async fn shutdown(&self) {
        self.session.stop().await;
    }

    /// Stage `.torrent` bytes in the managed sidecar. Returns the final path.
    ///
    /// Refuses to write when no sidecar directory is configured, when the id
    /// is not a safe single path component, or when the bytes exceed 8 MiB.
    pub fn store_metainfo(&self, download_id: &str, bytes: &[u8]) -> Result<PathBuf, TorrentError> {
        check_metainfo_len(bytes)?;
        let dir = self.metainfo_dir.as_ref().ok_or_else(|| {
            TorrentError::InvalidSource("no torrent metainfo directory is configured".into())
        })?;
        let path = metainfo_sidecar_path(dir, download_id)?;
        if path.exists() {
            return Ok(path);
        }
        let temporary = dir.join(format!(".{download_id}.torrent.tmp"));
        std::fs::write(&temporary, bytes)?;
        match std::fs::rename(&temporary, &path) {
            Ok(()) => {}
            Err(error) if path.exists() => {
                // Another writer won the race; keep theirs.
                let _ = std::fs::remove_file(&temporary);
                debug!(?error, "metainfo sidecar already existed");
            }
            Err(error) => {
                let _ = std::fs::remove_file(&temporary);
                return Err(error.into());
            }
        }
        info!(path = %path.display(), "staged torrent metainfo");
        Ok(path)
    }

    /// Path of the staged metainfo for a download id, if the sidecar is configured.
    pub fn metainfo_path(&self, download_id: &str) -> Result<Option<PathBuf>, TorrentError> {
        match &self.metainfo_dir {
            Some(dir) => metainfo_sidecar_path(dir, download_id).map(Some),
            None => Ok(None),
        }
    }

    /// Remove staged metainfo. Missing files are not an error.
    pub fn remove_metainfo(&self, download_id: &str) -> Result<(), TorrentError> {
        let Some(dir) = &self.metainfo_dir else {
            return Ok(());
        };
        let path = metainfo_sidecar_path(dir, download_id)?;
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn file_entries(
        &self,
        torrent: &Arc<librqbit::ManagedTorrent>,
    ) -> Result<Vec<crate::metainfo::TorrentFileEntry>, TorrentError> {
        torrent
            .with_metadata(|metadata| crate::metainfo::file_entries(&metadata.info))
            .map_err(|error| TorrentError::Engine(error.to_string()))
    }

    fn prepare_sub_folder(&self, sub_folder: Option<&str>) -> Result<Option<String>, TorrentError> {
        let Some(sub_folder) = sub_folder else {
            return Ok(None);
        };
        let resolved = resolve_within(&self.download_dir, sub_folder)?;
        std::fs::create_dir_all(&resolved)?;
        ensure_contained(&self.download_dir, &resolved)?;
        let relative = resolved
            .strip_prefix(&self.download_dir)
            .unwrap_or_else(|_| Path::new(""));
        if relative.as_os_str().is_empty() {
            return Ok(None);
        }
        Ok(Some(relative.to_string_lossy().replace('\\', "/")))
    }
}

/// Maximum size of a staged `.torrent`; re-exported for callers.
pub const TORRENT_METAINFO_LIMIT: usize = MAX_METAINFO_BYTES;

fn metainfo_sidecar_path(dir: &Path, download_id: &str) -> Result<PathBuf, TorrentError> {
    let valid = !download_id.is_empty()
        && download_id.len() <= 128
        && download_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !valid {
        return Err(TorrentError::PathEscape(format!(
            "invalid torrent metainfo id {download_id:?}"
        )));
    }
    let path = dir.join(format!("{download_id}.torrent"));
    if !path.starts_with(dir) {
        return Err(TorrentError::PathEscape(path.display().to_string()));
    }
    Ok(path)
}

fn validate_torrent_url(url: &str) -> Result<(), TorrentError> {
    let parsed = Url::parse(url)
        .map_err(|error| TorrentError::InvalidSource(format!("invalid .torrent URL: {error}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(TorrentError::InvalidSource(
            ".torrent URLs must use http or https".into(),
        ));
    }
    Ok(())
}

fn absolute(path: &Path) -> Result<PathBuf, TorrentError> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    Ok(std::env::current_dir()?.join(path))
}
