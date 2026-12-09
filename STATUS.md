# Status

Updated: M2 complete - transfer engine, queue engine and headless CLI are working.

## Milestones

| Milestone | State |
|---|---|
| M0 skeleton and contracts | done |
| M1 foundation crates | done |
| M2 transfer engine + queue + CLI | done |
| M3 feature parity modules | not started |
| M4 UI shell (Tauri + renderer) | not started |
| M5 packaging and legacy data import | not started |

## What exists

- `moth-core`: domain types, errors, planner, GCRA rate limiter, backoff, byte
  helpers, If-Range selection. 119 tests.
- `moth-db`: SQLite driver (WAL + synchronous=FULL), schema v1 with forward-only
  migrations, repositories for downloads/chunks/settings/queue plans/media. 40 tests.
- `moth-net`: probe, open_range, open_file on reqwest with range validation,
  If-Range, manual redirects and cross-origin credential stripping. 32 tests.
- `moth-engine`:
  - sparse positional writer and checksums,
  - crash recovery reconciled against the disk,
  - download task with the fsync-before-commit barrier,
  - queue engine: concurrency slots, pause/resume/cancel/retry, priorities,
    events, stats, graceful shutdown.
  - 29 tests, including real local-server transfers, resume, and concurrency.
- `moth-app`: headless `moth download <url> --output <file>` CLI. A hard-killed
  32 MiB transfer resumed and produced a byte-identical SHA-256 output.

`cargo test --workspace`: 221 tests passing.

## Open items

- The CLI drives `DownloadTask` directly; switching it to `DownloadEngine` is a
  small cleanup once the ingest path exists.
- `QueuePlan` types should move from `moth-db` to `moth-core`.
- Full categorizer parity (the transfer core has a simplified extension map).
- `EngineError` has no structured context field; `Retry-After` is a message hint.
- Activity events are not emitted (no ActivityRepository yet).
- Torrent exclusion in recovery is a TODO until the torrent engine lands.

## Next actions

1. Ingest loopback server + agent API (port of `src/main/ingest/server.ts`).
2. M3 modules: media pipeline and tags, torrent engine, Hugging Face, queue plans.
3. M4: Tauri shell hosting the existing renderer; compare against `docs/baseline/`.
