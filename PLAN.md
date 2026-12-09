# Plan

Full Rust rewrite of Moth Download Manager. Milestones are sequential; each one ends with
`cargo test --workspace` green and a status update here.

## M0 - Skeleton and contracts

- Cargo workspace, crate boundaries, domain types and error contract.
- Working documents and resume script.
- Exit: `cargo build` succeeds.

## M1 - Foundation crates

Parallel workstreams, one owner each:

- **A. moth-core pure logic** - planner (chunk sizing, plan, validate, bitmap, Content-Range,
  connections), GCRA rate limiter, backoff, byte formatting, If-Range selection.
- **B. moth-db** - connection (WAL + synchronous=FULL), forward-only migrations, repositories
  for downloads / chunks / settings / queue plans, defensive row mapping.
- **C. moth-net** - probe (HEAD then 1-byte GET), open_range (206 validation, Content-Range
  consistency, If-Range, identity encoding), open_file, manual redirects with credential
  stripping.

Exit: each crate has unit/integration tests against real I/O where relevant, and the workspace
builds.

## M2 - Transfer engine and headless CLI

- Sparse positional writer with per-chunk cursors.
- DownloadTask: prepare, multi-worker transfer, quota clipping, checkpoints, completeChunk
  (fsync then commit), finalise (verify, promote, record).
- Recovery: reconcile DB against disk, re-digest completed chunks, promoted-file window.
- Engine queue: concurrency, pause/resume/cancel/retry, settings.
- Headless `moth-app download <url> -o <path>` command.
- Integration tests: hostile local HTTP server (drops, ignores ranges, truncated bodies,
  changing bodies), crash recovery byte-identical test.

Exit: interrupted downloads resume and the result is byte-identical; corrupt rows are dropped.

## M3 - Feature parity modules

- Media pipeline (yt-dlp/ffmpeg orchestration, staged output, full-decode validation).
- Media tags (ID3v2.3, MP4, Vorbis) and artwork.
- Torrent engine (native Rust) with file selection and per-torrent caps.
- Hugging Face metadata browser and batch staging.
- Queue plans (window/focus), scheduler.
- Ingest loopback API, agent API, browser-extension compatibility.
- Media metadata service and merge precedence.

## M4 - UI shell

- Tauri v2 shell hosting the existing React renderer.
- Rust commands and event bridge for every IPC channel the renderer uses.
- Flow mode, dialogs, plans, HF view all functional.

## M5 - Packaging and migration

- Windows installer, bundled helpers, extension packaging.
- Import an existing TypeScript `moth.db` (migration milestone).
- Smoke and end-to-end tests; release notes.
