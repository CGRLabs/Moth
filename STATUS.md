# Status

Updated: M3 nearly complete, M4 shell running - all crates green.

## Milestones

| Milestone | State |
|---|---|
| M0 skeleton and contracts | done |
| M1 foundation crates | done |
| M2 transfer engine + queue + CLI | done |
| M3 feature parity modules | nearly done - see remaining |
| M4 UI shell (Tauri + renderer) | in progress - shell runs, 12 IPC methods wired |
| M5 packaging and legacy data import | not started |

## Crates (root workspace)

| Crate | State | Tests |
|---|---|---|
| moth-core | types, planner, rate limiter, backoff, queue plan types | 119 |
| moth-db | SQLite driver, schema, repositories | 40 |
| moth-net | probe / range / file HTTP transport | 32 |
| moth-engine | writer, checksums, recovery, task, queue engine, plans, scheduler | 29 + 10 plan tests |
| moth-ingest | loopback ingest + `/api/v1` agent API | 20 |
| moth-media | ID3 / MP4 / FLAC / Ogg tags, artwork | 67 |
| moth-huggingface | URL parsing, tree inspection, batch requests | 36 |
| moth-torrent | native librqbit engine, selection, limits, metainfo | 42 |
| moth-app | `moth download`, `moth serve` | build |

`cargo test --workspace`: 396 tests passing.

## Desktop shell

`desktop/` is a self-contained Tauri v2 app reusing the React renderer with a
single `moth_dispatch` command bridge. Renderer bundle and Rust shell both
build; `npm run tauri dev` verified. 12 IPC methods wired, the rest return a
structured "not implemented yet" error. Events forwarded: downloadProgress,
downloadUpserted, downloadFinished, downloadFailed, downloadRemoved,
engineStats, queuePlansChanged, speedHistory, recoveryReport.

## Proven end to end

- Hard-killed 32 MiB transfer resumed to a byte-identical SHA-256 output.
- `moth serve` loopback agent API (status/add/list/auth) against the real engine.
- GUI parity baseline in `docs/baseline/`.

## Remaining for M3 parity

- MediaService: merge file tags with the media repository, artwork protocol,
  write-after-download hook.
- Hugging Face auth token storage and the engine request-auth hook.
- Ingest media routing (resolver / yt-dlp) and scheduler fields.
- Engine integration of the torrent engine and of torrent file selection.
- Download categorizer parity.
- v2-only magnets: librqbit resolves v1 btih only; hybrid works (parity gap).

## Remaining for M4

- Map the rest of the preload contract in `desktop/src-tauri/src/lib.rs`
  (stageDownload, setSettings, rescanDisk, pauseAll/resumeAll, clearCompleted,
  torrent/media/HF/extension/window methods).
- Artwork protocol and media events.
- Side-by-side comparison against `docs/baseline/`.

## Open items

- `EngineError` has no structured context field; `Retry-After` is a message hint.
- Activity events are not emitted (no ActivityRepository yet).
- Legacy TypeScript database import is M5.
