//! Resolves and applies media metadata for a download.
//!
//! One entry point serves three callers - the download task on completion, the
//! ingest endpoint when the extension supplies page metadata, and the UI when
//! the user edits a field by hand. Keeping the merge rules in one place is what
//! stops "the extension said one thing and the file says another" from becoming
//! a second implementation.
//!
//! Merge precedence, highest first: `manual` > `page` > `file` > `filename`.
//! A field already supplied by a higher layer always wins, and a manual edit is
//! never overwritten by an automatic pass.
//!
//! Every failure is logged and swallowed: metadata is an enhancement and must
//! never be able to fail a download.

use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use moth_db::{Database, MediaFormat, MediaMetadata, MediaMetadataSource, MediaRepository};
use moth_media::{
    Artwork, ArtworkMime, MediaFormat as TagFormat, MediaTags, MediaWriteResult, StoredArtwork,
    WriteOptions,
};

use crate::types::{MediaHint, MediaMetadataPatch, MediaMetadataView, MediaResolutionOptions};

/// How long a page artwork request may take before it is abandoned.
pub const ARTWORK_FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// Construction options for [`MediaService`].
///
/// `db` owns a SQLite connection. The desktop shell runs several connections
/// against the same WAL database already (the engine holds one, the shell holds
/// another for metadata reads), so giving the media service its own connection
/// keeps it independent without sharing a lock with the engine.
#[derive(Debug)]
pub struct MediaServiceOptions {
    pub db: Database,
    /// Base URL the artwork protocol is mounted on, e.g.
    /// `moth-artwork://file/`.
    pub artwork_base: String,
    /// Directory where artwork files live (usually `<user data>/artwork`).
    pub artwork_dir: PathBuf,
    /// Read tags already embedded in the downloaded file.
    pub read_embedded_tags: bool,
    /// Write resolved tags into the downloaded file after a download.
    pub write_media_tags: bool,
}

/// Media metadata resolution backed by `moth-db` and `moth-media`.
///
/// The connection lives behind a mutex so the service is `Send + Sync` (the
/// desktop shell stores it in application state) and async futures can be
/// spawned. The lock is only ever held for a synchronous database call, never
/// across an `.await`.
#[derive(Debug)]
pub struct MediaService {
    db: Mutex<Database>,
    artwork_base: String,
    artwork_dir: PathBuf,
    read_embedded_tags: bool,
    write_media_tags: bool,
}

impl MediaService {
    pub fn new(options: MediaServiceOptions) -> Self {
        let MediaServiceOptions {
            db,
            artwork_base,
            artwork_dir,
            read_embedded_tags,
            write_media_tags,
        } = options;
        Self {
            db: Mutex::new(db),
            artwork_base,
            artwork_dir,
            read_embedded_tags,
            write_media_tags,
        }
    }

    /// Runs `f` against a repository while holding the connection lock.
    ///
    /// The closure must stay synchronous - the lock is not held across awaits.
    pub fn with_repos<T>(&self, f: impl FnOnce(&MediaRepository<'_>) -> T) -> T {
        let guard = self.lock_db();
        f(&MediaRepository::new(&guard))
    }

    pub fn artwork_dir(&self) -> &Path {
        &self.artwork_dir
    }

    pub fn artwork_base(&self) -> &str {
        &self.artwork_base
    }

    /// The view the UI consumes, or `None` when the download has no metadata.
    pub fn get_view(&self, download_id: &str) -> Option<MediaMetadataView> {
        self.with_repos(|repos| match repos.get(download_id) {
            Ok(row) => row.map(|row| to_view(&row, &self.artwork_base)),
            Err(error) => {
                tracing::warn!(download_id, error = %error, "could not read media metadata");
                None
            }
        })
    }

    /// Stores page title and artwork as soon as a media page has been resolved.
    ///
    /// A manual row is never overwritten: only missing artwork may be filled.
    pub async fn resolve_page_hint(
        &self,
        download_id: &str,
        hint: &MediaHint,
    ) -> Option<MediaMetadataView> {
        if hint.title.is_none() && hint.page_image.is_none() {
            return self.get_view(download_id);
        }
        self.resolve_page_hint_inner(download_id, hint)
            .await
            .or_else(|| self.get_view(download_id))
    }

    /// Resolves metadata for a just-finished download.
    ///
    /// Precedence, highest first: `manual` > `page` > `file` > `filename`.
    /// Embedded tags are read only when the service was built with
    /// `read_embedded_tags`; tags are written back only when
    /// `write_media_tags` is on and there is something to write.
    ///
    /// Every failure is logged and swallowed. Metadata is an enhancement; it
    /// must never be the reason a download fails.
    pub async fn resolve_after_download(
        &self,
        download_id: &str,
        file_path: &Path,
        hint: Option<&MediaHint>,
    ) -> Option<MediaMetadataView> {
        self.resolve_after_download_with(
            download_id,
            file_path,
            hint,
            MediaResolutionOptions::default(),
        )
        .await
    }

    /// [`Self::resolve_after_download`] with per-call opt-outs.
    pub async fn resolve_after_download_with(
        &self,
        download_id: &str,
        file_path: &Path,
        hint: Option<&MediaHint>,
        behavior: MediaResolutionOptions,
    ) -> Option<MediaMetadataView> {
        self.resolve_after_download_inner(download_id, file_path, hint, behavior)
            .await
            .or_else(|| self.get_view(download_id))
    }

    /// Applies a manual edit from the UI. `manual` outranks every other source
    /// from now on.
    pub fn apply_manual_edit(
        &self,
        download_id: &str,
        patch: &MediaMetadataPatch,
    ) -> Option<MediaMetadataView> {
        self.with_repos(|repos| {
            let mut row = match repos.get(download_id) {
                Ok(Some(row)) => row,
                Ok(None) => return None,
                Err(error) => {
                    tracing::warn!(download_id, error = %error, "could not read media metadata");
                    return None;
                }
            };

            patch.title.apply_to(&mut row.title);
            patch.artist.apply_to(&mut row.artist);
            patch.album_artist.apply_to(&mut row.album_artist);
            patch.album.apply_to(&mut row.album);
            patch.track.apply_to(&mut row.track);
            patch.disc.apply_to(&mut row.disc);
            patch.year.apply_to(&mut row.year);
            patch.genre.apply_to(&mut row.genre);

            row.source = MediaMetadataSource::Manual;
            row.updated_at = now_ms();

            if let Err(error) = repos.upsert(&row) {
                tracing::warn!(download_id, error = %error, "could not store media metadata");
                return None;
            }
            Some(to_view(&row, &self.artwork_base))
        })
    }

    /// Pushes the current metadata into the downloaded file on demand.
    ///
    /// This is an explicit user action, so it ignores `write_media_tags`
    /// (which only governs the automatic pass).
    pub fn write_to_file(&self, download_id: &str, file_path: &Path) -> MediaWriteResult {
        let row = match self.with_repos(|repos| repos.get(download_id)) {
            Ok(Some(row)) => row,
            Ok(None) => return MediaWriteResult::skipped("No metadata for this download"),
            Err(error) => {
                tracing::warn!(download_id, error = %error, "could not read media metadata");
                return MediaWriteResult::skipped("Could not read metadata");
            }
        };

        // The stored path is untrusted input from the database: only its file
        // name is used, and that name is resolved inside the artwork directory.
        let artwork = row
            .artwork_path
            .as_deref()
            .and_then(|path| Path::new(path).file_name())
            .and_then(|name| self.resolve_artwork_request(&name.to_string_lossy()))
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|data| {
                moth_media::sniff_image_mime(&data).map(|mime| Artwork { data, mime })
            });

        let tags = MediaTags {
            format: to_tag_format(row.format),
            title: row.title.clone(),
            artist: row.artist.clone(),
            album_artist: row.album_artist.clone(),
            album: row.album.clone(),
            track: row.track.and_then(|value| u32::try_from(value).ok()),
            disc: row.disc.and_then(|value| u32::try_from(value).ok()),
            year: row.year.and_then(|value| u32::try_from(value).ok()),
            genre: row.genre.clone(),
            artwork,
        };

        let result = moth_media::write_tags(file_path, &tags, &WriteOptions::default());
        if result.written {
            let at = now_ms();
            if !self.mark_written(download_id, at) {
                tracing::warn!(download_id, "tags written but written_at was not recorded");
            }
        }
        result
    }

    /// Plain storage path for a known artwork file name.
    ///
    /// Use [`Self::resolve_artwork_request`] at the protocol boundary, where
    /// the name comes from a URL.
    pub fn artwork_path_for(&self, filename: &str) -> PathBuf {
        self.artwork_dir.join(filename)
    }

    /// Resolves a requested artwork file name safely inside the artwork
    /// directory, or `None` when it would escape.
    pub fn resolve_artwork_request(&self, requested: &str) -> Option<PathBuf> {
        resolve_within(&self.artwork_dir, requested)
    }

    // --- internals ---------------------------------------------------------

    async fn resolve_page_hint_inner(
        &self,
        download_id: &str,
        hint: &MediaHint,
    ) -> Option<MediaMetadataView> {
        let existing = self.get_row(download_id);
        let manual = existing
            .as_ref()
            .is_some_and(|row| row.source == MediaMetadataSource::Manual);
        let format = existing.as_ref().map(|row| row.format).unwrap_or_default();
        let hint_tags = hint.to_tags(to_tag_format(format));

        let mut artwork_path = existing.as_ref().and_then(|row| row.artwork_path.clone());
        let mut artwork_mime = existing.as_ref().and_then(|row| row.artwork_mime.clone());
        let mut artwork_bytes = existing.as_ref().and_then(|row| row.artwork_bytes);

        // Only fetch when nothing is stored yet: a page hint arrives early and
        // the same image would otherwise be fetched on every re-resolution.
        if artwork_path.is_none() {
            if let Some(url) = hint.page_image.as_deref() {
                if let Some(stored) = self.fetch_artwork(url).await {
                    artwork_path = Some(stored.path.to_string_lossy().into_owned());
                    artwork_mime = Some(stored.mime.as_str().to_owned());
                    artwork_bytes = Some(stored.bytes as i64);
                }
            }
        }

        let now = now_ms();
        let mut row = match existing {
            Some(row) => row,
            None => MediaMetadata {
                download_id: download_id.to_owned(),
                format,
                source: MediaMetadataSource::Page,
                created_at: now,
                updated_at: now,
                ..MediaMetadata::default()
            },
        };

        if !manual {
            if let Some(title) = hint_tags.title {
                row.title = Some(title);
            }
            if let Some(artist) = hint_tags.artist {
                row.artist = Some(artist);
            }
            if let Some(album_artist) = hint_tags.album_artist {
                row.album_artist = Some(album_artist);
            }
            if let Some(album) = hint_tags.album {
                row.album = Some(album);
            }
            if let Some(track) = hint_tags.track {
                row.track = Some(i64::from(track));
            }
            if let Some(year) = hint_tags.year {
                row.year = Some(i64::from(year));
            }
            if let Some(genre) = hint_tags.genre {
                row.genre = Some(genre);
            }
            row.source = MediaMetadataSource::Page;
        }

        if row.artwork_path.is_none() {
            row.artwork_path = artwork_path;
            row.artwork_mime = artwork_mime;
            row.artwork_bytes = artwork_bytes;
        }
        row.updated_at = now;

        if !self.upsert_row(&row) {
            return None;
        }
        Some(to_view(&row, &self.artwork_base))
    }

    async fn resolve_after_download_inner(
        &self,
        download_id: &str,
        file_path: &Path,
        hint: Option<&MediaHint>,
        behavior: MediaResolutionOptions,
    ) -> Option<MediaMetadataView> {
        let existing = self.get_row(download_id);
        let effective_hint = hint.filter(|hint| hint.has_content());
        // `read_tags_from_file` never fails: it returns an empty tag set.
        let file_tags = self
            .read_embedded_tags
            .then(|| moth_media::read_tags_from_file(file_path));

        if effective_hint.is_none() && file_tags.is_none() && existing.is_none() {
            return None;
        }

        let format = file_tags
            .as_ref()
            .map(|tags| tags.format)
            .filter(|format| *format != TagFormat::Unknown)
            .map(from_tag_format)
            .or_else(|| {
                existing
                    .as_ref()
                    .map(|row| row.format)
                    .filter(|format| *format != MediaFormat::Unknown)
            })
            .unwrap_or_default();

        let hint_tags = effective_hint.map(|hint| hint.to_tags(to_tag_format(format)));

        // Highest precedence first; `fill_missing_from` never replaces a value
        // an earlier (higher) layer already supplied.
        let mut layers: Vec<MediaTags> = Vec::new();
        if let Some(row) = &existing {
            if row.source == MediaMetadataSource::Manual {
                layers.push(row_tags(row));
            }
        }
        if let Some(tags) = &hint_tags {
            layers.push(tags.clone());
        }
        if let Some(row) = &existing {
            if row.source == MediaMetadataSource::Page {
                layers.push(row_tags(row));
            }
        }
        if let Some(tags) = &file_tags {
            layers.push(tags.clone());
        }
        if let Some(row) = &existing {
            if row.source == MediaMetadataSource::File {
                layers.push(row_tags(row));
            }
        }
        if let Some(row) = &existing {
            if row.source == MediaMetadataSource::Filename {
                layers.push(row_tags(row));
            }
        }

        let mut merged = merge_layers(&layers);
        merged.format = to_tag_format(format);
        let has_tags = merged.has_any_tag();

        // Artwork: keep what is stored and only replace it with an image that
        // was actually validated and stored. A failed fetch leaves the row alone.
        let mut artwork_path = existing.as_ref().and_then(|row| row.artwork_path.clone());
        let mut artwork_mime = existing.as_ref().and_then(|row| row.artwork_mime.clone());
        let mut artwork_bytes = existing.as_ref().and_then(|row| row.artwork_bytes);
        if behavior.fetch_artwork {
            if let Some(url) = hint.and_then(|hint| hint.page_image.as_deref()) {
                if let Some(stored) = self.fetch_artwork(url).await {
                    artwork_path = Some(stored.path.to_string_lossy().into_owned());
                    artwork_mime = Some(stored.mime.as_str().to_owned());
                    artwork_bytes = Some(stored.bytes as i64);
                }
            }
        }

        // Ascending precedence, so the last assignment is the winner.
        let has_manual = existing
            .as_ref()
            .is_some_and(|row| row.source == MediaMetadataSource::Manual);
        let mut source = MediaMetadataSource::Filename;
        if existing
            .as_ref()
            .is_some_and(|row| row.source == MediaMetadataSource::File)
        {
            source = MediaMetadataSource::File;
        }
        if file_tags.as_ref().is_some_and(|tags| tags.has_any_tag()) {
            source = MediaMetadataSource::File;
        }
        if existing
            .as_ref()
            .is_some_and(|row| row.source == MediaMetadataSource::Page)
        {
            source = MediaMetadataSource::Page;
        }
        if hint_tags.is_some() {
            source = MediaMetadataSource::Page;
        }
        if has_manual {
            source = MediaMetadataSource::Manual;
        }

        let now = now_ms();
        let mut row = MediaMetadata {
            download_id: download_id.to_owned(),
            format,
            title: merged.title.clone(),
            artist: merged.artist.clone(),
            album_artist: merged.album_artist.clone(),
            album: merged.album.clone(),
            track: merged.track.map(i64::from),
            disc: merged.disc.map(i64::from),
            year: merged.year.map(i64::from),
            genre: merged.genre.clone(),
            artwork_path,
            artwork_mime,
            artwork_bytes,
            source,
            written_at: existing.as_ref().and_then(|row| row.written_at),
            created_at: existing.as_ref().map(|row| row.created_at).unwrap_or(now),
            updated_at: now,
        };

        if !self.upsert_row(&row) {
            return None;
        }

        let write_requested = self.write_media_tags && behavior.write_tags;
        if write_requested && has_tags {
            let result = moth_media::write_tags(file_path, &merged, &WriteOptions::default());
            if result.written {
                let at = now_ms();
                if self.mark_written(download_id, at) {
                    row.written_at = Some(at);
                }
            } else {
                tracing::info!(
                    download_id,
                    reason = result.reason.as_deref().unwrap_or("unknown"),
                    "media tags were not written"
                );
            }
        } else if !write_requested && has_tags {
            tracing::debug!(download_id, "media tag writing is disabled");
        }

        Some(to_view(&row, &self.artwork_base))
    }

    /// Downloads a page image, validates it and stores it content-addressed.
    /// `None` covers every failure: network, status, size and signature.
    async fn fetch_artwork(&self, url: &str) -> Option<StoredArtwork> {
        match self.try_fetch_artwork(url).await {
            Ok(stored) => {
                if stored.is_none() {
                    tracing::warn!(url, "page artwork was unavailable or rejected");
                }
                stored
            }
            Err(error) => {
                tracing::warn!(url, error = %error, "could not fetch page artwork");
                None
            }
        }
    }

    async fn try_fetch_artwork(&self, url: &str) -> Result<Option<StoredArtwork>, reqwest::Error> {
        let client = reqwest::Client::builder()
            .timeout(ARTWORK_FETCH_TIMEOUT)
            .build()?;
        let response = client.get(url).send().await?;
        if !response.status().is_success() {
            tracing::warn!(
                url,
                status = response.status().as_u16(),
                "page artwork request failed"
            );
            return Ok(None);
        }
        let bytes = response.bytes().await?;
        match moth_media::store_artwork(&bytes, &self.artwork_dir) {
            Ok(stored) => Ok(stored),
            Err(error) => {
                tracing::warn!(url, error = %error, "could not store page artwork");
                Ok(None)
            }
        }
    }

    fn lock_db(&self) -> MutexGuard<'_, Database> {
        // A panic while holding the lock must not disable metadata forever.
        self.db
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn get_row(&self, download_id: &str) -> Option<MediaMetadata> {
        self.with_repos(|repos| match repos.get(download_id) {
            Ok(row) => row,
            Err(error) => {
                tracing::warn!(download_id, error = %error, "could not read media metadata");
                None
            }
        })
    }

    fn upsert_row(&self, row: &MediaMetadata) -> bool {
        self.with_repos(|repos| match repos.upsert(row) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(download_id = %row.download_id, error = %error, "could not store media metadata");
                false
            }
        })
    }

    fn mark_written(&self, download_id: &str, at: i64) -> bool {
        self.with_repos(|repos| match repos.mark_written(download_id, at) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(download_id, error = %error, "could not record written_at");
                false
            }
        })
    }
}

/// Builds the view the UI consumes, turning a stored path into a URL.
///
/// Only the file name travels in the URL. A full path would not parse as a URL
/// host, and the artwork protocol resolves the real location server-side.
pub fn to_view(row: &MediaMetadata, artwork_base: &str) -> MediaMetadataView {
    MediaMetadataView {
        download_id: row.download_id.clone(),
        format: row.format,
        title: row.title.clone(),
        artist: row.artist.clone(),
        album_artist: row.album_artist.clone(),
        album: row.album.clone(),
        track: row.track,
        disc: row.disc,
        year: row.year,
        genre: row.genre.clone(),
        artwork_url: row
            .artwork_path
            .as_deref()
            .and_then(|path| Path::new(path).file_name())
            .map(|name| artwork_url(artwork_base, &name.to_string_lossy())),
        artwork_mime: row.artwork_mime.as_deref().and_then(ArtworkMime::parse),
        artwork_bytes: row.artwork_bytes,
        source: row.source,
        written_at: row.written_at,
    }
}

/// Resolves `requested` inside `root`, rejecting anything that is not a single
/// ordinary file name.
///
/// This is the artwork-protocol boundary: the request comes from a URL, so it
/// is untrusted. `..`, absolute paths, drive prefixes and nested paths are all
/// rejected rather than normalised away. When both paths exist, canonical
/// forms are compared as well, so a symlink cannot escape the directory.
pub fn resolve_within(root: &Path, requested: &str) -> Option<PathBuf> {
    // Artwork names are hashes: they never contain a separator or a NUL. Check
    // both separators on every platform so a Windows-style request cannot slip
    // through as an ordinary file name on Unix.
    if requested.is_empty()
        || requested.contains('/')
        || requested.contains('\\')
        || requested.contains('\0')
        || is_reserved_device_name(requested)
    {
        return None;
    }

    let relative = Path::new(requested);
    let mut components = relative.components();
    let Component::Normal(name) = components.next()? else {
        return None;
    };
    if components.next().is_some() {
        return None;
    }

    let candidate = root.join(name);
    if !candidate.starts_with(root) {
        return None;
    }

    if let (Ok(canonical_root), Ok(canonical_candidate)) = (
        std::fs::canonicalize(root),
        std::fs::canonicalize(&candidate),
    ) {
        if !canonical_candidate.starts_with(&canonical_root) {
            return None;
        }
    }

    Some(candidate)
}

/// Windows device names are resolved even below a directory, so opening
/// `artwork/CON` would talk to the console instead of a file. Stored artwork
/// names are hashes; rejecting these costs nothing.
fn is_reserved_device_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end_matches(' ')
        .trim_end_matches('.')
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|suffix| suffix.len() == 1 && suffix.as_bytes()[0].is_ascii_digit())
}

fn artwork_url(base: &str, filename: &str) -> String {
    let encoded = encode_uri_component(filename);
    if base.ends_with('/') {
        format!("{base}{encoded}")
    } else {
        format!("{base}/{encoded}")
    }
}

/// Equivalent of the JavaScript `encodeURIComponent` for the characters that
/// can appear in a stored artwork name (non-ASCII included).
fn encode_uri_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(byte as char),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn merge_layers(layers: &[MediaTags]) -> MediaTags {
    let mut merged = MediaTags::default();
    for layer in layers {
        merged.fill_missing_from(layer);
    }
    merged
}

fn row_tags(row: &MediaMetadata) -> MediaTags {
    MediaTags {
        format: to_tag_format(row.format),
        title: row.title.clone(),
        artist: row.artist.clone(),
        album_artist: row.album_artist.clone(),
        album: row.album.clone(),
        track: row.track.and_then(|value| u32::try_from(value).ok()),
        disc: row.disc.and_then(|value| u32::try_from(value).ok()),
        year: row.year.and_then(|value| u32::try_from(value).ok()),
        genre: row.genre.clone(),
        artwork: None,
    }
}

fn to_tag_format(format: MediaFormat) -> TagFormat {
    TagFormat::parse(format.as_str())
}

fn from_tag_format(format: TagFormat) -> MediaFormat {
    MediaFormat::parse(format.as_str())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}
