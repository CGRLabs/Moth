# Moth Desktop (Tauri v2 shell)

The desktop frontend for the Rust rewrite: the existing React renderer from the
TypeScript app, hosted in a Tauri v2 window and talking to the Rust engine over
one generic IPC bridge.

```
desktop/
  src/            React renderer (copied from Moth-DL/src/renderer/src)
    shared/       shared domain/IPC types (copied from Moth-DL/src/shared)
    bridge.ts     installs window.moth on top of Tauri invoke/listen
  src-tauri/      Tauri v2 crate: one moth_dispatch command + event forwarding
```

## Run

```
npm install
npm run tauri dev
```

`npm run dev` alone serves the renderer in a plain browser; `window.moth` then
falls back to the read-only fixture in `src/moth-browser-stub.ts`. Renderer-only
build:

```
npm run build
```

Rust shell build (from `desktop/src-tauri`):

```
cargo build
```

Do not run packaging yet (M5); `npm run tauri build` is out of scope.

## How the bridge works

The Electron preload exposed `window.moth.invoke.<method>` and
`window.moth.on.<event>`. `src/bridge.ts` reproduces that contract (the
original `MothApi` declaration is re-derived from `src/shared/ipc.ts` because
the preload's own types depend on Electron and Node):

- every invoke is `tauri invoke('moth_dispatch', { method: <original channel>,
  args: <payload> })`;
- every event subscription is `tauri listen('moth:event:<event>')`, returning
  the synchronous unsubscribe function the renderer's React effects expect.

The Rust side (`src-tauri/src/lib.rs`) matches on the original channel strings
from `src/shared/ipc.ts`. Engine events are re-emitted with the original
`moth:event:*` names.

## What is wired

IPC methods backed by the current Rust engine:

| Renderer method | Rust engine call |
|---|---|
| `listDownloads` | `DownloadEngine::get_snapshots` |
| `getDownload` | `DownloadEngine::get_snapshot` |
| `addDownload` | `DownloadEngine::add` |
| `pauseDownload` | `DownloadEngine::pause` |
| `resumeDownload` | `DownloadEngine::resume` |
| `cancelDownload` | `DownloadEngine::cancel` |
| `retryDownload` | `DownloadEngine::retry` |
| `removeDownload` | `DownloadEngine::remove` |
| `getSettings` | app-settings JSON persisted in the `settings` table |
| `getStats` | `DownloadEngine::get_stats` |
| `listQueuePlans` | `QueuePlanRepository::list` |
| `runRecovery` | `DownloadEngine::rescan(None)` |

Every other IPC method rejects with
`{ code: "PRECONDITION_FAILED", message: "Not implemented in the Rust rewrite yet", retryable: false }`.

Forwarded Tauri events:

- `downloadProgress`, `downloadUpserted`, `downloadFinished`,
  `downloadFailed`, `downloadRemoved`
- `engineStats` (on every engine event)
- `queuePlansChanged` (when the engine queue changes)
- `speedHistory` (1 Hz sample of aggregate speed)
- `recoveryReport` (startup recovery summary replayed after mount, and after
  a manual `runRecovery`)

Not forwarded yet: `settingsChanged`, `logLine`, `mediaUpdated`,
`schedulerFired`, `themeChanged`.

## Deliberate deviations

- `visual-review.ts` was dropped. It is a dev-only integration with the
  external `@cgrlabs/visual-review-client` package; the Tauri shell has no
  visual-review harness.
- `moth-browser-stub.ts` is kept as a fallback for browser-only previews. It
  only installs when `window.moth` is absent.
- The production CSP lives in `src-tauri/tauri.conf.json`, not in
  `index.html`, so Vite's dev server (React refresh preamble + HMR websocket)
  keeps working.
- `stageDownload` is not aliased to `addDownload`: the renderer's Add dialog
  uses it, so adding through the dialog reports the structured
  "not implemented" error until the lead maps it.

## Layout notes

`desktop/src-tauri/Cargo.toml` contains an empty `[workspace]` table: the repo
root is a cargo workspace for the engine crates, and this crate is deliberately
standalone. The Tauri crate depends on `moth-core`, `moth-db`, `moth-engine`
and `moth-net` by path.
