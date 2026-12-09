//! Offline engine tests: no live swarm, no trackers, no DHT.

mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};

use common::{tiny_multifile, tiny_single_file};
use moth_torrent::{
    AddTorrentOptions, FetchFuture, MetainfoFetcher, TorrentEngine, TorrentEngineConfig,
    TorrentError, TorrentHandle, TorrentSource,
};

fn test_config(dir: &Path) -> TorrentEngineConfig {
    let mut config = TorrentEngineConfig::new(dir);
    config.listen_port = None;
    config.enable_dht = false;
    config.enable_trackers = false;
    config
}

async fn test_engine(dir: &Path) -> TorrentEngine {
    TorrentEngine::new(test_config(dir)).await.unwrap()
}

fn paused() -> AddTorrentOptions {
    AddTorrentOptions {
        paused: true,
        ..Default::default()
    }
}

#[derive(Default)]
struct StaticFetcher {
    response: Mutex<Option<Result<Vec<u8>, String>>>,
    calls: Mutex<Vec<String>>,
}

impl StaticFetcher {
    fn returning(bytes: Vec<u8>) -> Arc<Self> {
        let fetcher = Self::default();
        *fetcher.response.lock().unwrap() = Some(Ok(bytes));
        Arc::new(fetcher)
    }

    fn failing(message: &str) -> Arc<Self> {
        let fetcher = Self::default();
        *fetcher.response.lock().unwrap() = Some(Err(message.to_string()));
        Arc::new(fetcher)
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl MetainfoFetcher for StaticFetcher {
    fn fetch(&self, url: &str) -> FetchFuture<'_> {
        self.calls.lock().unwrap().push(url.to_string());
        let response = self
            .response
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| Err("no response configured".into()));
        Box::pin(async move { response.map_err(TorrentError::Fetch) })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn adds_torrent_and_reports_progress() {
    let temp = tempfile::tempdir().unwrap();
    let engine = test_engine(temp.path()).await;
    let built = tiny_multifile();

    let handle = engine
        .add(
            TorrentSource::TorrentFileBytes(built.bytes.clone()),
            paused(),
        )
        .await
        .unwrap();

    let files = handle.files().unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].path, "a.txt");
    assert_eq!(handle.info_hash(), built.info_hash);
    assert_eq!(handle.name().as_deref(), Some("tiny"));

    let progress = handle.progress();
    assert_eq!(progress.total_size, 16);
    assert_eq!(progress.wanted_size, 16);
    assert_eq!(progress.downloaded, 0);
    assert_eq!(progress.left_until_done, 16);
    assert!(!progress.finished);
    assert!(!progress.is_complete());

    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn saved_selection_is_validated_and_applied() {
    let temp = tempfile::tempdir().unwrap();
    let engine = test_engine(temp.path()).await;
    let built = tiny_multifile();

    let handle = engine
        .add(
            TorrentSource::TorrentFileBytes(built.bytes.clone()),
            paused(),
        )
        .await
        .unwrap();

    assert_eq!(handle.set_files(&[1]).await.unwrap(), 8);
    assert_eq!(handle.selected_files(), Some(vec![1]));
    let progress = handle.progress();
    assert_eq!(progress.wanted_size, 8);
    assert_eq!(progress.left_until_done, 8);

    assert!(handle.set_files(&[]).await.is_err());
    assert!(handle.set_files(&[0, 0]).await.is_err());
    assert!(handle.set_files(&[9]).await.is_err());

    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mismatched_saved_selection_is_rejected_at_add() {
    let temp = tempfile::tempdir().unwrap();
    let engine = test_engine(temp.path()).await;
    let built = tiny_multifile();

    for files in [vec![5], vec![0, 0], vec![]] {
        let error = engine
            .add(
                TorrentSource::TorrentFileBytes(built.bytes.clone()),
                AddTorrentOptions {
                    files: Some(files),
                    paused: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(error, TorrentError::InvalidFileSelection(_)));
    }

    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pause_and_resume_are_idempotent() {
    let temp = tempfile::tempdir().unwrap();
    let engine = test_engine(temp.path()).await;
    let built = tiny_single_file();

    let handle = engine
        .add(
            TorrentSource::TorrentFileBytes(built.bytes.clone()),
            paused(),
        )
        .await
        .unwrap();
    assert!(handle.is_paused());
    handle.pause().await.unwrap();
    handle.resume().await.unwrap();
    assert!(!handle.is_paused());
    handle.resume().await.unwrap();
    handle.stop().await.unwrap();
    assert!(handle.is_paused());

    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rejects_sub_kib_limits() {
    let temp = tempfile::tempdir().unwrap();
    let engine = test_engine(temp.path()).await;
    let built = tiny_single_file();

    let error = engine
        .add(
            TorrentSource::TorrentFileBytes(built.bytes.clone()),
            AddTorrentOptions {
                download_limit: Some(512),
                paused: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(error, TorrentError::LimitTooSmall("download")));

    // A valid limit is accepted.
    engine
        .add(
            TorrentSource::TorrentFileBytes(built.bytes),
            AddTorrentOptions {
                download_limit: Some(1024 * 1024),
                upload_limit: Some(2048),
                paused: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rejects_escaping_sub_folder() {
    let temp = tempfile::tempdir().unwrap();
    let engine = test_engine(temp.path()).await;
    let built = tiny_single_file();

    let error = engine
        .add(
            TorrentSource::TorrentFileBytes(built.bytes.clone()),
            AddTorrentOptions {
                sub_folder: Some("../escape".into()),
                paused: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(error, TorrentError::PathEscape(_)));

    // Contained sub-folders are accepted.
    engine
        .add(
            TorrentSource::TorrentFileBytes(built.bytes),
            AddTorrentOptions {
                sub_folder: Some("job/sub".into()),
                paused: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(temp.path().join("job").join("sub").is_dir());

    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn fetches_and_stages_remote_metainfo() {
    let temp = tempfile::tempdir().unwrap();
    let built = tiny_multifile();
    let fetcher = StaticFetcher::returning(built.bytes.clone());
    let mut config = test_config(temp.path());
    config.metainfo_dir = Some(temp.path().join("metainfo"));
    let engine = TorrentEngine::with_fetcher(config, fetcher.clone())
        .await
        .unwrap();

    let url = "https://example.com/tiny.torrent";
    let handle = engine
        .add(
            TorrentSource::TorrentFileUrl(url.into()),
            AddTorrentOptions {
                download_id: Some("download-1".into()),
                paused: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(fetcher.calls(), vec![url.to_string()]);
    assert_eq!(handle.files().unwrap().len(), 2);
    let staged = engine.metainfo_path("download-1").unwrap().unwrap();
    assert_eq!(std::fs::read(&staged).unwrap(), built.bytes);
    assert!(staged.starts_with(temp.path().join("metainfo")));

    engine.remove_metainfo("download-1").unwrap();
    assert!(!staged.exists());
    engine.remove_metainfo("download-1").unwrap();

    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rejects_oversized_remote_metainfo() {
    let temp = tempfile::tempdir().unwrap();
    let fetcher = StaticFetcher::returning(vec![0u8; moth_torrent::MAX_METAINFO_BYTES + 1]);
    let engine = TorrentEngine::with_fetcher(test_config(temp.path()), fetcher)
        .await
        .unwrap();

    let error = engine
        .add(
            TorrentSource::TorrentFileUrl("https://example.com/too-big.torrent".into()),
            paused(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, TorrentError::MetainfoTooLarge(_)));
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn fetch_failures_and_bad_urls_are_reported() {
    let temp = tempfile::tempdir().unwrap();
    let fetcher = StaticFetcher::failing("connection refused");
    let engine = TorrentEngine::with_fetcher(test_config(temp.path()), fetcher)
        .await
        .unwrap();

    let error = engine
        .add(
            TorrentSource::TorrentFileUrl("https://example.com/x.torrent".into()),
            paused(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, TorrentError::Fetch(_)));

    for url in ["file:///x.torrent", "not a url"] {
        let error = engine
            .add(TorrentSource::TorrentFileUrl(url.into()), paused())
            .await
            .unwrap_err();
        assert!(matches!(error, TorrentError::InvalidSource(_)));
    }

    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rejects_v2_only_magnets() {
    let temp = tempfile::tempdir().unwrap();
    let engine = test_engine(temp.path()).await;
    let v2 =
        "magnet:?xt=urn:btmh:1220caf1e1c30e81cb361b9ee167c4aa64228a7fa4fa9f6105232b28ad099f3a302e";
    let error = engine
        .add(TorrentSource::Magnet(v2.into()), paused())
        .await
        .unwrap_err();
    assert!(matches!(error, TorrentError::UnsupportedMagnetV2));
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn remove_stops_managing_the_torrent() {
    let temp = tempfile::tempdir().unwrap();
    let engine = test_engine(temp.path()).await;
    let built = tiny_single_file();

    let handle = engine
        .add(TorrentSource::TorrentFileBytes(built.bytes), paused())
        .await
        .unwrap();
    let id = handle.id();
    assert!(engine.get(id).is_some());
    handle.remove(true).await.unwrap();
    assert!(engine.get(id).is_none());

    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn metainfo_sidecar_ids_are_contained() {
    let temp = tempfile::tempdir().unwrap();
    let mut config = test_config(temp.path());
    config.metainfo_dir = Some(temp.path().join("metainfo"));
    let engine = TorrentEngine::new(config).await.unwrap();
    let built = tiny_single_file();

    assert!(matches!(
        engine.store_metainfo("../escape", &built.bytes),
        Err(TorrentError::PathEscape(_))
    ));
    assert!(matches!(
        engine.store_metainfo("bad/id", &built.bytes),
        Err(TorrentError::PathEscape(_))
    ));
    assert!(engine.store_metainfo("", &built.bytes).is_err());
    assert!(matches!(
        engine.store_metainfo("ok", &[]),
        Err(TorrentError::MetainfoTooLarge(_))
    ));

    let path = engine.store_metainfo("ok", &built.bytes).unwrap();
    assert_eq!(path.file_name().unwrap(), "ok.torrent");
    // A second store keeps the first copy.
    assert_eq!(engine.store_metainfo("ok", &built.bytes).unwrap(), path);

    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn wait_for_completion_rejects_a_paused_torrent() {
    let temp = tempfile::tempdir().unwrap();
    let engine = test_engine(temp.path()).await;
    let built = tiny_single_file();
    let handle = engine
        .add(TorrentSource::TorrentFileBytes(built.bytes), paused())
        .await
        .unwrap();
    let error = handle.wait_for_completion().await.unwrap_err();
    assert!(matches!(error, TorrentError::StoppedBeforeCompletion));
    engine.shutdown().await;
}

#[test]
fn engine_types_are_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<TorrentEngine>();
    assert_send_sync::<TorrentHandle>();
    assert_send_sync::<moth_torrent::TorrentProgress>();
    assert_send_sync::<TorrentError>();
}
