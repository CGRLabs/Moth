//! Integration tests for the media metadata service.
//!
//! Exercises the real path: a temp SQLite database, real media files on disk,
//! the tag reader/writer and a real local HTTP server for artwork. Catches the
//! class of bug where each piece works alone but the wiring does not.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use moth_db::schema::migrate;
use moth_db::{Database, MediaMetadata, MediaMetadataSource};
use moth_media::{MediaFormat as TagFormat, MediaTags, WriteOptions};
use moth_media_service::{
    MediaHint, MediaMetadataPatch, MediaService, MediaServiceOptions, Patch, to_view,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A unique temporary directory removed on drop.
///
/// Declared before the service in each test so the database connection drops
/// first (Windows refuses to delete an open database).
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "moth-media-service-{tag}-{}-{nanos}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open_db(dir: &TempDir) -> Database {
    let db = Database::open(dir.path().join("moth.db")).expect("open test database");
    migrate(&db).expect("migrate test database");
    db
}

/// `media_metadata.download_id` is a foreign key, so every metadata row needs
/// its download to exist first - exactly like the real app.
fn seed_download(db: &Database, id: &str) {
    db.execute(
        "INSERT INTO downloads (id, url, filename, temp_path, status, created_at, updated_at)
         VALUES (?, ?, ?, ?, 'completed', 1, 1)",
        [
            id,
            "https://example.test/file.mp3",
            "file.mp3",
            "file.mp3.mothpart",
        ],
    )
    .expect("seed download");
}

fn options(
    db: Database,
    dir: &TempDir,
    read_embedded_tags: bool,
    write_media_tags: bool,
) -> MediaServiceOptions {
    MediaServiceOptions {
        db,
        artwork_base: "moth-artwork://file/".to_owned(),
        artwork_dir: dir.path().join("artwork"),
        read_embedded_tags,
        write_media_tags,
    }
}

fn service_for(
    dir: &TempDir,
    ids: &[&str],
    read_embedded_tags: bool,
    write_media_tags: bool,
) -> MediaService {
    let db = open_db(dir);
    for id in ids {
        seed_download(&db, id);
    }
    MediaService::new(options(db, dir, read_embedded_tags, write_media_tags))
}

/// A minimal MPEG frame; enough for format detection and tag writing.
const MINIMAL_MP3: &[u8] = &[0xff, 0xfb, 0x90, 0x00, 0x01, 0x02, 0x03, 0x04];

fn write_mp3(path: &Path, tags: &MediaTags) {
    std::fs::write(path, MINIMAL_MP3).expect("write fixture");
    if tags.has_any_tag() {
        let result = moth_media::write_tags(path, tags, &WriteOptions::default());
        assert!(
            result.written,
            "fixture tag write failed: {:?}",
            result.reason
        );
    }
}

fn tags(title: &str, artist: Option<&str>) -> MediaTags {
    MediaTags {
        title: Some(title.to_owned()),
        artist: artist.map(str::to_owned),
        ..MediaTags::empty(TagFormat::Mp3)
    }
}

fn hint(title: &str) -> MediaHint {
    MediaHint {
        title: Some(title.to_owned()),
        ..MediaHint::default()
    }
}

fn image_hint(url: String) -> MediaHint {
    MediaHint {
        page_image: Some(url),
        ..MediaHint::default()
    }
}

fn patch_title(title: &str) -> MediaMetadataPatch {
    MediaMetadataPatch {
        title: Patch::Set(title.to_owned()),
        ..MediaMetadataPatch::default()
    }
}

fn png_bytes() -> Vec<u8> {
    let mut bytes = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
    bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R']);
    bytes
}

fn oversized_png() -> Vec<u8> {
    let mut bytes = png_bytes();
    bytes.resize(moth_media::MAX_ARTWORK_BYTES + 1, 0);
    bytes
}

/// Serves one canned HTTP response (forever, for any request) and returns its
/// URL. Enough for artwork fetches; no framework needed.
async fn serve(body: Vec<u8>, status: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind server");
    let addr = listener.local_addr().expect("server address");
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let body = body.clone();
            tokio::spawn(async move {
                let mut scratch = [0u8; 2048];
                let _ = socket.read(&mut scratch).await;
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Type: image/png\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&body).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    format!("http://{addr}/cover.png")
}

// ---------------------------------------------------------------------------
// Merge precedence
// ---------------------------------------------------------------------------

#[tokio::test]
async fn precedence_runs_filename_then_file_then_page_then_manual() {
    let dir = TempDir::new("precedence");
    let service = service_for(&dir, &["dl-precedence"], true, false);
    let path = dir.path().join("track.mp3");
    std::fs::write(&path, MINIMAL_MP3).unwrap();
    let id = "dl-precedence";

    // Nothing anywhere: the source is the filename fallback.
    let view = service
        .resolve_after_download(id, &path, None)
        .await
        .expect("view");
    assert_eq!(view.source, MediaMetadataSource::Filename);

    // Embedded tags beat the filename.
    write_mp3(&path, &tags("File Title", Some("File Artist")));
    let view = service
        .resolve_after_download(id, &path, None)
        .await
        .expect("view");
    assert_eq!(view.source, MediaMetadataSource::File);
    assert_eq!(view.title.as_deref(), Some("File Title"));

    // A page hint beats the file.
    let view = service
        .resolve_after_download(id, &path, Some(&hint("Page Title")))
        .await
        .expect("view");
    assert_eq!(view.source, MediaMetadataSource::Page);
    assert_eq!(view.title.as_deref(), Some("Page Title"));

    // A manual edit beats everything, including a later page hint.
    let edited = service
        .apply_manual_edit(id, &patch_title("Manual Title"))
        .expect("manual edit");
    assert_eq!(edited.source, MediaMetadataSource::Manual);

    let view = service
        .resolve_after_download(id, &path, Some(&hint("Later Page Title")))
        .await
        .expect("view");
    assert_eq!(view.source, MediaMetadataSource::Manual);
    assert_eq!(view.title.as_deref(), Some("Manual Title"));
}

#[tokio::test]
async fn stored_page_row_outranks_file_tags_when_no_hint_is_supplied() {
    let dir = TempDir::new("page-vs-file");
    let service = service_for(&dir, &["dl-page-vs-file"], true, false);
    let path = dir.path().join("page.mp3");
    std::fs::write(&path, MINIMAL_MP3).unwrap();
    let id = "dl-page-vs-file";

    service
        .resolve_page_hint(id, &hint("Stored Page Title"))
        .await
        .expect("page hint");
    write_mp3(&path, &tags("File Title", None));

    let view = service
        .resolve_after_download(id, &path, None)
        .await
        .expect("view");
    assert_eq!(view.source, MediaMetadataSource::Page);
    assert_eq!(view.title.as_deref(), Some("Stored Page Title"));
}

#[tokio::test]
async fn a_manual_edit_survives_an_automatic_pass() {
    let dir = TempDir::new("manual-survives");
    let service = service_for(&dir, &["dl-manual"], true, false);
    let path = dir.path().join("edit.mp3");
    std::fs::write(&path, MINIMAL_MP3).unwrap();
    let id = "dl-manual";

    service
        .resolve_after_download(id, &path, Some(&hint("Automatic")))
        .await
        .expect("automatic pass");
    service
        .apply_manual_edit(id, &patch_title("Manual"))
        .expect("edit");

    let view = service
        .resolve_after_download(id, &path, Some(&hint("Automatic Again")))
        .await
        .expect("view");
    assert_eq!(view.source, MediaMetadataSource::Manual);
    assert_eq!(view.title.as_deref(), Some("Manual"));
}

// ---------------------------------------------------------------------------
// Artwork
// ---------------------------------------------------------------------------

#[tokio::test]
async fn page_artwork_is_stored_and_the_url_contains_only_the_file_name() {
    let dir = TempDir::new("artwork");
    let service = service_for(&dir, &["dl-artwork"], true, false);
    let id = "dl-artwork";
    let image = png_bytes();

    let url = serve(image.clone(), "200 OK").await;
    let view = service
        .resolve_page_hint(
            id,
            &MediaHint {
                title: Some("Art".to_owned()),
                page_image: Some(url),
                ..MediaHint::default()
            },
        )
        .await
        .expect("view");

    let artwork_url = view.artwork_url.expect("artwork url");
    let name = artwork_url
        .strip_prefix("moth-artwork://file/")
        .expect("artwork base");
    assert!(
        !name.contains('/'),
        "URL must carry only the file name: {name}"
    );
    assert!(
        !name.contains('\\'),
        "URL must carry only the file name: {name}"
    );
    assert_eq!(view.artwork_mime, Some(moth_media::ArtworkMime::Png));
    assert_eq!(view.artwork_bytes, Some(image.len() as i64));
    assert!(dir.path().join("artwork").join(name).is_file());
}

#[tokio::test]
async fn artwork_fetch_failure_is_swallowed() {
    let dir = TempDir::new("artwork-fail");
    let service = service_for(&dir, &["dl-artwork-fail"], true, false);
    let path = dir.path().join("fail.mp3");
    std::fs::write(&path, MINIMAL_MP3).unwrap();
    let id = "dl-artwork-fail";

    // 404.
    let url = serve(png_bytes(), "404 Not Found").await;
    let view = service
        .resolve_page_hint(id, &image_hint(url.clone()))
        .await
        .expect("a failed fetch must still produce a view");
    assert!(view.artwork_url.is_none());

    // Bytes that are not an image.
    let url = serve(b"definitely not an image".to_vec(), "200 OK").await;
    let view = service
        .resolve_after_download(id, &path, Some(&image_hint(url)))
        .await
        .expect("a rejected image must not fail resolution");
    assert!(view.artwork_url.is_none());

    // Unreachable host: bind a port, then drop the listener.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let view = service
        .resolve_page_hint(id, &image_hint(format!("http://{addr}/gone.png")))
        .await
        .expect("a connection error must not fail resolution");
    assert!(view.artwork_url.is_none());
}

#[tokio::test]
async fn oversized_artwork_is_rejected_and_the_stored_image_is_kept() {
    let dir = TempDir::new("artwork-huge");
    let service = service_for(&dir, &["dl-artwork-huge"], false, false);
    let id = "dl-artwork-huge";

    let good = serve(png_bytes(), "200 OK").await;
    service
        .resolve_page_hint(id, &image_hint(good))
        .await
        .expect("view");
    let before = service
        .with_repos(|repos| repos.get(id))
        .unwrap()
        .expect("row");
    let before_url = service.get_view(id).expect("view").artwork_url;

    let huge = serve(oversized_png(), "200 OK").await;
    service
        .resolve_after_download(id, &dir.path().join("huge.mp3"), Some(&image_hint(huge)))
        .await
        .expect("view");

    let after = service
        .with_repos(|repos| repos.get(id))
        .unwrap()
        .expect("row");
    assert_eq!(after.artwork_path, before.artwork_path);
    assert_eq!(after.artwork_mime, before.artwork_mime);
    assert_eq!(after.artwork_bytes, before.artwork_bytes);
    assert_eq!(service.get_view(id).expect("view").artwork_url, before_url);
}

// ---------------------------------------------------------------------------
// Tag writing
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tag_writing_disabled_leaves_the_file_byte_identical() {
    let dir = TempDir::new("write-off");
    let service = service_for(&dir, &["dl-write-off"], true, false);
    let path = dir.path().join("off.mp3");
    std::fs::write(&path, MINIMAL_MP3).unwrap();
    let id = "dl-write-off";
    let before = std::fs::read(&path).unwrap();

    let view = service
        .resolve_after_download(id, &path, Some(&hint("Page Title")))
        .await
        .expect("view");

    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(view.written_at, None);
}

#[tokio::test]
async fn tag_writing_enabled_embeds_tags_and_records_written_at() {
    let dir = TempDir::new("write-on");
    let service = service_for(&dir, &["dl-write-on"], true, true);
    let path = dir.path().join("on.mp3");
    std::fs::write(&path, MINIMAL_MP3).unwrap();
    let id = "dl-write-on";

    let hint = MediaHint {
        title: Some("Page Title".to_owned()),
        artist: Some("Page Artist".to_owned()),
        ..MediaHint::default()
    };
    let view = service
        .resolve_after_download(id, &path, Some(&hint))
        .await
        .expect("view");

    let written_at = view.written_at.expect("written_at recorded");
    assert!(written_at > 0);
    assert_eq!(
        service
            .with_repos(|repos| repos.get(id))
            .unwrap()
            .expect("row")
            .written_at,
        Some(written_at)
    );

    let read = moth_media::read_tags_from_file(&path);
    assert_eq!(read.title.as_deref(), Some("Page Title"));
    assert_eq!(read.artist.as_deref(), Some("Page Artist"));
}

#[tokio::test]
async fn per_call_opt_out_skips_the_write_even_when_enabled() {
    let dir = TempDir::new("write-opt-out");
    let service = service_for(&dir, &["dl-opt-out"], true, true);
    let path = dir.path().join("opt-out.mp3");
    std::fs::write(&path, MINIMAL_MP3).unwrap();
    let before = std::fs::read(&path).unwrap();

    let view = service
        .resolve_after_download_with(
            "dl-opt-out",
            &path,
            Some(&hint("Page Title")),
            moth_media_service::MediaResolutionOptions {
                write_tags: false,
                fetch_artwork: false,
            },
        )
        .await
        .expect("view");

    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(view.written_at, None);
}

// ---------------------------------------------------------------------------
// Unicode and views
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unicode_metadata_survives_the_round_trip() {
    let dir = TempDir::new("unicode");
    let service = service_for(&dir, &["dl-unicode"], true, true);
    let path = dir.path().join("unicode.mp3");
    std::fs::write(&path, MINIMAL_MP3).unwrap();
    let id = "dl-unicode";
    let title = "日本語のタイトル";
    let artist = "Тест-исполнитель";
    let album = "アルバム";

    let hint = MediaHint {
        title: Some(title.to_owned()),
        artist: Some(artist.to_owned()),
        album: Some(album.to_owned()),
        ..MediaHint::default()
    };
    let view = service
        .resolve_after_download(id, &path, Some(&hint))
        .await
        .expect("view");
    assert_eq!(view.title.as_deref(), Some(title));
    assert_eq!(view.artist.as_deref(), Some(artist));

    let read = moth_media::read_tags_from_file(&path);
    assert_eq!(read.title.as_deref(), Some(title));
    assert_eq!(read.artist.as_deref(), Some(artist));
    assert_eq!(read.album.as_deref(), Some(album));
}

#[test]
fn async_entry_points_are_send_for_the_desktop_shell() {
    fn assert_send<T: Send>(value: T) -> T {
        value
    }

    let dir = TempDir::new("send");
    let service = service_for(&dir, &["dl-send"], true, false);
    let path = dir.path().join("send.mp3");
    let hint = hint("Title");

    let after = service.resolve_after_download("dl-send", &path, Some(&hint));
    let _ = assert_send(after);
    let page = service.resolve_page_hint("dl-send", &hint);
    let _ = assert_send(page);
}

#[test]
fn view_serializes_camel_case_with_a_filename_only_artwork_url() {
    let row = MediaMetadata {
        download_id: "dl-view".to_owned(),
        format: moth_db::MediaFormat::Mp3,
        title: Some("Title".to_owned()),
        artwork_path: Some("artwork/abc.png".to_owned()),
        artwork_mime: Some("image/png".to_owned()),
        artwork_bytes: Some(3),
        source: MediaMetadataSource::Manual,
        written_at: Some(7),
        ..MediaMetadata::default()
    };

    let view = to_view(&row, "moth-artwork://file/");
    assert_eq!(
        view.artwork_url.as_deref(),
        Some("moth-artwork://file/abc.png")
    );

    let json = serde_json::to_value(&view).unwrap();
    assert_eq!(json["downloadId"], "dl-view");
    assert_eq!(json["albumArtist"], serde_json::Value::Null);
    assert_eq!(json["artworkUrl"], "moth-artwork://file/abc.png");
    assert_eq!(json["artworkMime"], "image/png");
    assert_eq!(json["writtenAt"], 7);
    assert!(json.get("download_id").is_none());
}

// ---------------------------------------------------------------------------
// Path containment
// ---------------------------------------------------------------------------

#[test]
fn artwork_requests_must_stay_inside_the_artwork_directory() {
    let dir = TempDir::new("containment");
    let service = MediaService::new(options(
        Database::open_in_memory().expect("in-memory database"),
        &dir,
        true,
        false,
    ));
    let artwork_dir = dir.path().join("artwork");

    assert_eq!(
        service.resolve_artwork_request("cover.png"),
        Some(artwork_dir.join("cover.png"))
    );

    for hostile in [
        "",
        ".",
        "..",
        "../escape.png",
        "..\\escape.png",
        "nested/cover.png",
        "nested\\cover.png",
        "/absolute.png",
        "C:\\Windows\\win.ini",
        "cover.png\0.txt",
        "CON",
        "com1.png",
    ] {
        assert_eq!(
            service.resolve_artwork_request(hostile),
            None,
            "{hostile:?} must be rejected"
        );
    }
}
