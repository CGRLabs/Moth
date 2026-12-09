# Moth (Rust)

A from-scratch Rust rewrite of [Moth Download Manager](https://github.com/realLLUKS/Moth-DL).

The promise is unchanged: **a download that resumes after a crash is never silently corrupt.**
A chunk is marked complete only after its bytes are `fsync`'d, and recovery re-digests what the
database claims before trusting it.

## Layout

```
crates/
  moth-core/    domain types, errors, chunk planner, rate limiter, backoff  (no I/O)
  moth-db/      SQLite schema, migrations and repositories                 (all SQL lives here)
  moth-net/     HTTP transport: probe, ranges, If-Range, redirects
  moth-engine/  download task, recovery, queue engine                       (wiring of the above)
  moth-app/     binary entry point
```

The TypeScript original this is ported from lives in the sibling `Moth-DL` checkout and is the
behavioural specification until parity is reached.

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
