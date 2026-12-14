# Status

Updated: 2026-12-13 - full workspace gate re-run (602 tests green); status refreshed to match the code.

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
| moth-db | SQLite driver, schema, repositories | 50 |
| moth-net | probe / range / file HTTP transport | 32 |
| moth-engine | writer, checksums, recovery, task, queue, plans, torrent routing | 84 |
| moth-ingest | loopback ingest + agent API | 38 |
| moth-media | ID3 / MP4 / FLAC / Ogg tags, artwork | 67 |
| moth-huggingface | URL parsing, tree inspection, batch requests, OS-vault auth | 52 |
| moth-torrent | native librqbit engine | 43 |
| moth-media-service | metadata precedence, artwork, tag writing | 16 |
| moth-video | yt-dlp/ffmpeg pipeline, validation, helpers | 92 |
| moth-app | `moth download`, `moth serve`, `moth hf`, `moth import` | build |

`cargo test --workspace`: 601 tests passing (plus 1 doctest), re-run 2026-12-13. On a 16 GB
machine use `-j 2`: default build parallelism can exhaust memory during test codegen.

## Desktop shell (`desktop/`)

Tauri v2 hosting the React renderer with one `moth_dispatch` bridge.
All 74 invoke channels declared in `desktop/src/shared/ipc.ts` are handled (plus
three internal aliases): download lifecycle (add/stage/review/list/get/pause/
resume/cancel/retry/remove), pause-all/resume-all/clear-completed, priority,
speed/upload limit, quota, status, reorder/move, disk rescan + recovery, settings
read+write, engine stats, queue plans, Hugging Face inspect/status/connect/
disconnect/access/download, media metadata get/set, media tag writing, the
`moth-artwork://` protocol with a completion-time media resolve hook, torrent
file views/selection, extension install/status/token, window actions,
diagnostics, deeplinks and app paths/info.
Still unavailable: `moth:media:playlistPreview` and `moth:deeplink:register`;
browser-integration calls need the ingest server running.
Events not emitted yet: `download:log`, `log:line`, `scheduler:fired`, `theme:changed`.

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

- Media previews/playlists (`moth:media:playlistPreview`) and `moth:deeplink:register`.
- Extension media routing; forwarding of the log, scheduler and theme events.
- Media-page resolution for non-YouTube pages in the engine.

- Known limits: v2-only magnets unsupported by librqbit; no live swarm test.

## Open items

- `EngineError` has no structured context field; `Retry-After` is a message hint.
- Activity events are not emitted (no ActivityRepository yet).
- Torrent speed limits are applied at add time only.


