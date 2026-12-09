# Status

Updated: M1 in progress - A and B landed, C in flight, writer done.

## Current milestone: M1 - Foundation crates

| Task | Owner | State | Notes |
|---|---|---|---|
| A. moth-core pure logic | subagent | done | 119 tests: planner, rate limiter, backoff, bytes, If-Range |
| B. moth-db | subagent | done | 40 tests + 1 doctest: driver, schema v1, repositories |
| C. moth-net | subagent | in flight | probe, open_range, open_file + hostile-server tests |
| D. moth-engine writer | lead | done | SparseFileWriter, read_range, inspect_partial_file; 8 tests |
| E. moth-engine task + recovery | lead | queued | starts after C lands |
| F. headless CLI | lead | queued | after E |

## Done

- M0: workspace with 5 crates, shared domain types and error contract, docs, resume script.
- M1-A: `moth-core` planner / rate limiter / backoff / bytes / If-Range.
- M1-B: `moth-db` SQLite driver (WAL + FULL), consolidated schema v1, repositories.
- M1-D: `moth-engine` sparse writer.

## Open items from subagent reports

- `moth-core` should own `QueuePlan` and its enums; `moth-db` defines them temporarily.
- `moth-core` chunk ids are pid+time based; add the `uuid` dependency if canonical UUIDs are required.
- `withRetry` / sleep belong in `moth-engine` with tokio.

## Next actions

1. Integrate C; run `cargo test --workspace`.
2. Lead implements task + recovery in `moth-engine`.
3. Engine queue and headless CLI; hostile-server and crash-recovery integration tests.
