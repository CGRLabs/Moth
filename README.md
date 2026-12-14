<p align="center">
  <img src="desktop/src-tauri/icons/128x128.png" width="88" alt="Moth app icon">
</p>

# Moth

Moth Download Manager is a fast, crash-safe desktop download manager for Windows: a native Rust
engine with a Tauri + React interface.

It handles HTTP(S) downloads, torrents, Hugging Face models and datasets, and media files, with a
browser extension for capturing downloads, queue plans and speed limits, metadata and artwork
editing, and a yt-dlp / ffmpeg video pipeline.

The core promise: **a download that resumes after a crash is never silently corrupt.** A chunk is
marked complete only after its bytes are `fsync`'d, and recovery re-digests what the database claims
before trusting it.

## Screenshots

| Queue | First run | Classic layout |
|:---:|:---:|:---:|
| ![Queue](docs/screenshots/queue.png) | ![First run](docs/screenshots/empty-state.png) | ![Classic layout](docs/screenshots/classic-layout.png) |

| Settings | Midnight |
|:---:|:---:|
| ![Settings](docs/screenshots/settings.png) | ![Midnight](docs/screenshots/theme-midnight.png) |

| Moth Amber | Fieldnotes |
|:---:|:---:|
| ![Moth Amber](docs/screenshots/theme-amber.png) | ![Fieldnotes](docs/screenshots/theme-fieldnotes.png) |

## Layout

```
crates/
  moth-core/           domain types, errors, chunk planner, rate limiter, backoff  (no I/O)
  moth-db/             SQLite schema, migrations and repositories                  (all SQL lives here)
  moth-net/            HTTP transport: probe, ranges, If-Range, redirects
  moth-engine/         download task, recovery, queue engine                       (wiring of the above)
  moth-ingest/         loopback ingest + agent API, browser-extension install
  moth-media/          ID3 / MP4 / FLAC / Ogg tags and artwork
  moth-media-service/  metadata precedence, artwork storage, tag writing
  moth-huggingface/    Hugging Face URL parsing, tree inspection, batch requests, auth
  moth-torrent/        native librqbit torrent engine
  moth-video/          yt-dlp / ffmpeg media pipeline
  moth-app/            binary entry point
desktop/              Tauri v2 shell hosting the React renderer (one `moth_dispatch` bridge)
```

## Build and test

```bash
cargo build
cargo test
```

## Working documents

- `PLAN.md` — milestones and exit criteria
- `STATUS.md` — what is done, what is in flight, what is next
- `DECISIONS.md` — architecture decisions and their reasons
- `scripts/resume.ps1` — prints the current milestone, runs the gate, lists next tasks
