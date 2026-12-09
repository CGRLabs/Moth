# Status

Updated: M2 started - transfer engine and headless CLI are working end to end.

## Milestones

| Milestone | State |
|---|---|
| M0 skeleton and contracts | done |
| M1 foundation crates | done |
| M2 transfer engine + headless CLI | in progress - task/recovery/CLI done, queue engine next |
| M3 feature parity modules | not started |
| M4 UI shell (Tauri + renderer) | not started |
| M5 packaging and legacy data import | not started |

## M2 workstreams

| Task | Owner | State | Notes |
|---|---|---|---|
| Download task | lead | done | probe/plan/workers/checkpoint/complete/finalise; 4 integration tests |
| Sparse writer | lead | done | positional writes, cursors, fsync; 8 tests |
| Checksums | lead | done | fast/md5/sha1/sha256/sha512; 5 tests |
| Crash recovery | subagent | done | 9 tests against real DB + files |
| Headless CLI | lead | done | `moth download <url> --output <file>` resumes by URL |
| Queue engine | lead | next | concurrency, lifecycle, settings, scheduler |
| Ingest server + agent API | queued | | after the queue engine |

## Proof of the durability promise

A 32 MiB local transfer was hard-killed mid-run, then resumed with the same
command. The finished file matched the source SHA-256 exactly and no
`.mothpart` remained. The task's own integration tests also cover
range/no-range servers, a checksum mismatch that never promotes the file, and a
resume that does not re-request verified chunks.

## Validation

`cargo test --workspace`: 218 tests passing (119 core, 40 db, 26 engine, 2+30 net, 1 doctest).

## Open items

- `QueuePlan` types should move from `moth-db` to `moth-core`.
- Full categorizer parity (the transfer core has a simplified extension map).
- `EngineError` has no structured context field; `Retry-After` is a message hint.
- Activity events are not emitted (no ActivityRepository yet).
- Torrent exclusion in recovery is a TODO until the torrent engine lands.

## Next actions

1. Queue engine: concurrency slots, pause/resume/cancel/retry, settings store, event bus.
2. Ingest loopback server + agent API (port from `src/main/ingest/server.ts`).
3. M3 modules: media pipeline and tags, torrent engine, Hugging Face, queue plans.
4. M4: Tauri shell hosting the existing renderer; compare against `docs/baseline/`.
