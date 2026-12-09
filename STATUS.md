# Status

Updated: M3 in progress - media, Hugging Face and the ingest API landed; loopback agent API serving.

## Milestones

| Milestone | State |
|---|---|
| M0 skeleton and contracts | done |
| M1 foundation crates | done |
| M2 transfer engine + queue + CLI | done |
| M3 feature parity modules | in progress |
| M4 UI shell (Tauri + renderer) | not started |
| M5 packaging and legacy data import | not started |

## Crates

| Crate | State | Tests |
|---|---|---|
| moth-core | domain types, planner, rate limiter, backoff | 119 |
| moth-db | SQLite driver, schema, repositories | 40 |
| moth-net | probe / range / file HTTP transport | 32 |
| moth-engine | writer, checksums, recovery, task, queue engine | 29 |
| moth-ingest | loopback ingest + `/api/v1` agent API | 20 |
| moth-media | ID3 / MP4 / FLAC / Ogg tags, artwork | 67 |
| moth-huggingface | URL parsing, tree inspection, batch requests | 36 |
| moth-app | `moth download`, `moth serve` | build |

`cargo test --workspace`: 344 tests passing.

## Proven end to end

- Hard-killed 32 MiB transfer resumed to a byte-identical SHA-256 output.
- `moth serve` binds loopback, persists its pairing token, and the agent API
  (status, add, list, 401 on a bad token) works against the real engine.
- GUI parity baseline captured in `docs/baseline/` (queue, Flow, Hugging Face
  landing + inspected repo, plans, files).

## M3 remaining

- Torrent engine (native Rust; choose and record the crate).
- Queue plans (window/focus) + scheduler.
- MediaService: merge tags with `moth_db::MediaRepository`, artwork protocol,
  write-after-download hook.
- Hugging Face auth token storage and engine auth hook.
- Extension-facing ingest media routing (resolver/yt-dlp not ported yet).

## M4 next

- Tauri shell hosting the existing React renderer, Rust commands/events for
  every IPC channel, compared view by view against `docs/baseline/`.

## Open items

- `QueuePlan` types should move from `moth-db` to `moth-core`.
- Full categorizer parity (the transfer core has a simplified extension map).
- `EngineError` has no structured context field; `Retry-After` is a message hint.
- Activity events are not emitted (no ActivityRepository yet).
- Torrent exclusion in recovery is a TODO until the torrent engine lands.
