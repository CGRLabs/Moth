# Status

Updated: M0 complete, M1 started.

## Current milestone: M1 - Foundation crates

| Task | Owner | State | Notes |
|---|---|---|---|
| A. moth-core pure logic | subagent | in flight | planner, rate limiter, backoff, bytes, If-Range |
| B. moth-db | subagent | in flight | driver, schema, repositories |
| C. moth-net | subagent | in flight | probe, open_range, open_file |
| D. moth-engine task/recovery | lead | queued | starts after A-C land |
| E. headless CLI | lead | queued | after D |

## Done

- M0: workspace with 5 crates, shared domain types and error contract, docs, resume script.

## Next actions

1. Integrate A/B/C results; run `cargo test --workspace`.
2. Lead implements writer, task, recovery, engine.
3. Headless CLI + hostile-server and crash-recovery integration tests.
