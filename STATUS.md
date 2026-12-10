# Status

Updated: M3 nearly complete - torrent, media service, HF auth and the video pipeline landed.

## Milestones

| Milestone | State |
|---|---|
| M0 skeleton and contracts | done |
| M1 foundation crates | done |
| M2 transfer engine + queue + CLI | done |
| M3 feature parity modules | nearly done - media routing integrated |
| M4 UI shell (Tauri + renderer) | in progress - shell runs, most engine IPC wired |
| M5 packaging and legacy data import | done - installers build, legacy import verified |

## Crates

| Crate | State | Tests |
|---|---|---|
| moth-core | types, planner, rate limiter, backoff, plans, queue plans, torrent source parsing | 127 |
| moth-db | SQLite driver, schema, repositories | 40 |
| moth-net | probe / range / file HTTP transport | 32 |
| moth-engine | writer, checksums, recovery, task, queue, plans, torrent routing | 42 |
| moth-ingest | loopback ingest + agent API | 20 |
| moth-media | ID3 / MP4 / FLAC / Ogg tags, artwork | 67 |
| moth-huggingface | URL parsing, tree inspection, batch requests, OS-vault auth | 52 |
| moth-torrent | native librqbit engine | 42 |
| moth-media-service | metadata precedence, artwork, tag writing | 16 |
| moth-video | yt-dlp/ffmpeg pipeline, validation, helpers | 92 |
| moth-app | `moth download`, `moth serve`, `moth hf` | build |

`cargo test --workspace`: ~531 tests passing.

## Desktop shell (`desktop/`)

Tauri v2 hosting the React renderer with one `moth_dispatch` bridge.
Wired: download lifecycle (add/stage/list/get/pause/resume/cancel/retry/remove),
pause-all/resume-all/clear-completed, priority, speed limit, reorder, disk rescan,
settings read+write, engine stats, queue plan list, recovery, Hugging Face
inspect/status, media metadata get/set, media tag writing, and the
`moth-artwork://` protocol with a completion-time media resolve hook.
Still stubbed: torrent file views, media previews/playlists, HF download and
connect, extension/window methods, clipboard/theme helpers.

## Proven end to end

- Hard-killed 32 MiB transfer resumed to a byte-identical SHA-256 output.
- `moth serve` loopback agent API against the real engine.
- Real Hugging Face repository inspected; a 3.1 GiB HF file partially downloaded,
  killed and resumed without losing verified chunks; a GitHub release exe
  downloaded fully and verified.
- Desktop exe launches and renders; window sized to the original 1180x660.
- GUI parity baseline in `docs/baseline`.
- Windows installers (NSIS + MSI) built; `moth import` migrated a real legacy database
  (19 downloads, 3958 chunks, 30 settings, 18 media rows, zero warnings).

## Remaining

- Engine integration of the video pipeline (done).
- Desktop IPC for torrent/video/media panels; extension media routing.
- Media-page resolution for non-YouTube pages in the engine.

- Known limits: v2-only magnets unsupported by librqbit; no live swarm test.

## Open items

- `EngineError` has no structured context field; `Retry-After` is a message hint.
- Activity events are not emitted (no ActivityRepository yet).
- Torrent speed limits are applied at add time only.


