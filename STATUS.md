# Status

Updated: M1 in progress - A, B, C, writer and checksums landed; recovery in flight.

## Current milestone: M1 - Foundation crates

| Task | Owner | State | Notes |
|---|---|---|---|
| A. moth-core pure logic | subagent | done | 119 tests: planner, rate limiter, backoff, bytes, If-Range |
| B. moth-db | subagent | done | 40 tests + 1 doctest: driver, schema v1, repositories |
| C. moth-net | subagent | done | 32 tests: probe, open_range, open_file, hostile server |
| D. moth-engine writer | lead | done | SparseFileWriter, read_range, inspect_partial_file; 8 tests |
| E. moth-engine checksums | lead | done | fast/md5/sha1/sha256/sha512, range + whole-file; 5 tests |
| F. moth-engine recovery | subagent | in flight | port of core/recovery.ts against real DB + files |
| G. moth-engine task | lead | queued | after F |
| H. headless CLI | lead | queued | after G |

## Done

- M0: workspace with 5 crates, shared domain types and error contract, docs, resume script.
- M1-A/B/C, writer, checksums: `cargo test --workspace` green (199 tests before recovery).
- GUI parity baseline: `docs/baseline/` holds screenshots of the TypeScript app in the
  queue, Flow, Hugging Face (landing + inspected), plans and files views.

## Open items from subagent reports

- `moth-core` should own `QueuePlan` and its enums; `moth-db` defines them temporarily.
- `moth-core` chunk ids are pid+time based; add the `uuid` dependency if canonical UUIDs are required.
- `withRetry` / sleep belong in `moth-engine` with tokio.
- `EngineError` has no structured context field; `Retry-After` is currently a message hint.

## Next actions

1. Integrate recovery; run `cargo test --workspace`.
2. Lead implements the download task (fsync-before-commit barrier).
3. Engine queue and headless CLI; hostile-server and crash-recovery integration tests.
4. M4 UI shell compares against `docs/baseline/`.
