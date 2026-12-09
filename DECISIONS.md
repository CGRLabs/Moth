# Decisions

Architecture calls are recorded here with the reason, so a later session does not relitigate
them without evidence.

## D1 - Cargo workspace with one crate per layer

`moth-core` (pure), `moth-db` (all SQL), `moth-net` (transport), `moth-engine` (wiring),
`moth-app` (binary). Reason: it keeps the dependency direction one-way and lets a subagent own
one crate without touching another's files.

## D2 - rusqlite with bundled SQLite

Removes the native-addon problem the Electron app solved by using Node's built-in SQLite.
`bundled` means no system SQLite version drift on Windows.

## D3 - reqwest with rustls

One HTTP stack for all platforms and no OpenSSL dependency. Redirects are handled manually when
credentials must be stripped across origins.

## D4 - Native torrent engine, not the Transmission sidecar

The TS app shells out to Transmission because Node has no torrent engine. Rust does. Preferred
crate: librqbit (verify it is maintained and available at implementation time; record a
fallback here if not).

## D5 - UI shell: Tauri v2 hosting the existing React renderer

The user approved the current GUI, and the renderer is already typed, themed and dense.
A native Rust UI would throw that away for no user benefit. The *entire* engine, storage,
network, scheduler and agent API are Rust; the webview is only the view layer. If a fully
native UI is wanted later, it is a separate milestone behind the same command API.

## D6 - Legacy data import is its own milestone

M1-M2 start from a fresh schema that mirrors the current table shape. Reading an existing
TypeScript-app `moth.db` in place is important for real users, but it must not block the
engine port.

## D7 - Tests mirror the TypeScript strategy

Real local HTTP server, real temp SQLite, real files. Crash recovery is tested by killing
state partway and asserting a byte-identical resume. No mocking of the database or the socket.

## D8 - Subagent workstreams own disjoint files

The lead owns the shared contracts (`moth-core` types/errors), integration and final review.
A workstream never edits another workstream's crate.
