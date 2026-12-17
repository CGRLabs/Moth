//! Media-page resolution and the yt-dlp/FFmpeg pipeline.
//!
//! This crate owns everything between "the user asked for a media page" and
//! "a validated media file exists on disk":
//!
//! - [`youtube`] recognises YouTube pages (including embeds) without being
//!   fooled by lookalike hosts.
//! - [`helpers`] locates or downloads pinned yt-dlp/FFmpeg builds, verifies
//!   them and keeps every write contained in the helper directory.
//! - [`resolve`] runs yt-dlp's JSON dump, parses it and picks the best stream
//!   under the quality cap, preferring H.264/AAC.
//! - [`download`] builds the transfer argv, parses progress and pins resume
//!   identity with a redacted fingerprint.
//! - [`transcode`] transcodes, muxes, normalises and fully decodes a video
//!   before it can be reported complete.
//!
//! No database and no UI live here. Processes and network access are behind
//! injectable traits ([`process::ProcessRunner`], [`helpers::HelperSource`]),
//! so the whole crate is testable without a live yt-dlp or FFmpeg.

pub mod download;
pub mod extract;
pub mod helpers;
pub mod paths;
pub mod playlist;
pub mod process;
pub mod resolve;
pub mod transcode;
pub mod youtube;

pub use download::{
    PROGRESS_PREFIX, ProcessDownloadRunner, ProgressCallback, ResolvedYtDlpOutput,
    YtDlpDownloadOptions, YtDlpDownloadResult, YtDlpDownloadRunner, YtDlpFormatSelection,
    YtDlpProgress, YtDlpRunRequest, build_yt_dlp_download_args, clear_yt_dlp_work_directory,
    download_with_yt_dlp, ensure_yt_dlp_work_directory, normalize_reported_path,
    parse_yt_dlp_output_path, parse_yt_dlp_progress_line, read_fragment_key, resolve_yt_dlp_output,
    work_dir_has_fragments, write_fragment_key, yt_dlp_fragment_key, yt_dlp_work_directory,
};
pub use extract::{
    ExtractOptions, MAX_ENTRY_BYTES, ZipEntry, extract_binary_from_tar_buffer,
    extract_binary_from_zip_buffer, extract_ffmpeg_archive, parse_zip_central_directory,
    verify_ffmpeg_binary,
};
pub use helpers::{
    EnsureHelpersOptions, FfmpegAsset, FfmpegHelperPath, HELPER_BIN_DIR_NAME,
    HELPER_CHECKSUM_CAP_BYTES, HELPER_DOWNLOAD_CAP_BYTES, HelperAsset, HelperChecksumAlgorithm,
    HelperChecksumSource, HelperFetch, HelperKind, HelperPaths, HelperPlatform, HelperProgress,
    HelperProgressCallback, HelperSource, HttpHelperSource, YT_DLP_RELEASES_PAGE, YtDlpHelperPath,
    ensure_ffmpeg_helper, ensure_helpers, ensure_helpers_online, ensure_yt_dlp_helper,
    ffmpeg_asset_for, parse_checksum_file, resolve_bin_dir, yt_dlp_asset_for,
};
pub use paths::{
    ensure_dir, is_within, make_executable, normalize_path, path_exists, promote_staged,
    resolve_within, sanitize_filename,
};
pub use playlist::{
    MAX_PLAYLIST_ENTRIES, PlaylistEntry, PlaylistPreview, PlaylistPreviewOptions,
    build_yt_dlp_playlist_args, parse_yt_dlp_playlist_dump, resolve_playlist,
};
pub use process::{LineSink, ProcessOutput, ProcessRequest, ProcessRunner, StdProcessRunner};
pub use resolve::{
    AudioOutputFormat, MediaHint, MediaSubtitleTrack, MergeContainer, RESOLVER_TIMEOUT,
    ResolveVideoOptions, ResolvedVideo, VIDEO_MAX_HEIGHT, VIDEO_QUALITIES, VideoCaptureFormat,
    VideoHint, YtDlpDump, YtDlpFormat, YtDlpSubtitle, YtDlpThumbnail, build_yt_dlp_args,
    headers_for_resolved_audio, is_direct_copy_audio, parse_yt_dlp_dump, parse_yt_dlp_value,
    pick_format, resolve_video, sanitize_resolver_message,
};
pub use transcode::{
    MP3_VBR_QUALITY, MuxOptions, TRANSCODE_TIMEOUT, TranscodeOptions, VALIDATE_TIMEOUT,
    VideoStreamInfo, VideoValidationOptions, build_ffmpeg_args, build_ffmpeg_mux_args,
    build_video_normalize_args, is_playable_mp4, mux_audio_into_video, normalize_video_to_mp4,
    probe_video_codecs, transcode_to_mp3, validate_video_file, with_mp3_extension,
    with_video_extension,
};
pub use youtube::{is_youtube_page, is_youtube_url};
