//! Optional real-FFmpeg integration test.
//!
//! Skips (passes) when FFmpeg is not on PATH. When it is, a tiny generated
//! fixture must pass the same full-decode gate the engine uses before it may
//! report a video complete.

use std::path::PathBuf;

use moth_video::{
    ProcessRequest, ProcessRunner, StdProcessRunner, VideoValidationOptions, validate_video_file,
};

fn ffmpeg_on_path() -> Option<PathBuf> {
    let binary = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    std::env::var_os("PATH").and_then(|value| {
        std::env::split_paths(&value)
            .map(|directory| directory.join(binary))
            .find(|candidate| candidate.is_file())
    })
}

#[tokio::test]
async fn a_generated_fixture_passes_the_full_decode_gate() {
    let Some(ffmpeg) = ffmpeg_on_path() else {
        eprintln!("skipping: ffmpeg is not on PATH");
        return;
    };
    let directory = tempfile::tempdir().unwrap();
    let fixture = directory.path().join("fixture.mp4");
    let runner = StdProcessRunner::new();

    let generated = runner
        .run(
            ProcessRequest::new(&ffmpeg)
                .args([
                    "-y".to_string(),
                    "-f".to_string(),
                    "lavfi".to_string(),
                    "-i".to_string(),
                    "testsrc=size=320x240:rate=15".to_string(),
                    "-f".to_string(),
                    "lavfi".to_string(),
                    "-i".to_string(),
                    "sine=frequency=440:sample_rate=44100".to_string(),
                    "-t".to_string(),
                    "1".to_string(),
                    "-c:v".to_string(),
                    "mpeg4".to_string(),
                    "-q:v".to_string(),
                    "5".to_string(),
                    "-c:a".to_string(),
                    "aac".to_string(),
                    "-b:a".to_string(),
                    "64k".to_string(),
                    fixture.to_string_lossy().into_owned(),
                ])
                .timeout(std::time::Duration::from_secs(60)),
        )
        .await
        .expect("ffmpeg should run");
    assert!(
        generated.success(),
        "fixture generation failed: {}",
        generated.stderr
    );

    let info = validate_video_file(
        &runner,
        &ffmpeg,
        &fixture,
        &VideoValidationOptions::default(),
    )
    .await
    .expect("the generated fixture must pass the full decode check");
    assert!(info.video_codec.is_some());
    assert!(info.has_audio);
}
