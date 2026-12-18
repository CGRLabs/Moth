# Moth Desktop (Tauri v2 shell)

The desktop frontend for Moth: the React renderer in `src/`, hosted in a Tauri v2
window and talking to the native Rust engine over one generic IPC bridge.

```
desktop/
  src/            React renderer
    shared/       shared domain/IPC types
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

Packaging is wired (M5): `npm run tauri build` produces the NSIS and MSI installers.

### CLI sidecar

The desktop installer ships the `moth` CLI next to the app. `npm run stage-cli`
builds `moth-app` in release and copies it to
`src-tauri/binaries/moth-<target-triple>.exe` (Tauri's externalBin naming rule);
`npm run tauri build` runs it automatically before the frontend build. Set
`MOTH_CLI_BINARY` to stage an existing binary instead of building (cross
builds) and `MOTH_TARGET_TRIPLE` to override the resolved host triple. Run
`npm run stage-cli` once before `npm run tauri dev`, since the dev build also
expects the sidecar.

The NSIS installer appends the install folder to the per-user PATH
(`HKCU\Environment`, REG_EXPAND_SZ, no duplicates) through
`src-tauri/installer-hooks.nsh` and removes that entry again on uninstall. The
MSI ships `moth.exe` too but does not touch PATH.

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

All 74 invoke channels declared in `src/shared/ipc.ts` are handled by
`moth_dispatch` (plus three internal aliases: `moth:app:getPlaylistThumbnail`,
`moth:torrent:listFiles`, `moth:diagnostic:renderer-error`). The main groups:

- downloads: add/stage/review, list/get, pause/resume/cancel/retry/remove,
  pause-all/resume-all/clear-completed, priority, speed/upload limit, quota,
  status, reorder/move, verify, refresh URL, torrent files/selection
- engine: stats, recovery, disk rescan, queue plans
- settings: read/write
- app: paths/info, disk usage, media metadata get/set, media tag writing,
  window actions, diagnostics, deeplinks, quit
- Hugging Face: inspect/status/connect/disconnect/check access/download
- extension: status/install/setup/token, open folder
- media: duplicate check, playlist thumbnail, artwork protocol

`moth:media:playlistPreview` and `moth:deeplink:register` answer with an
"unavailable" error; browser-integration calls need the ingest server running.
A channel the shell does not match falls back to
`{ code: "PRECONDITION_FAILED", message: "Not implemented yet", retryable: false }`.

Forwarded Tauri events:

- `downloadProgress`, `downloadUpserted`, `downloadFinished`,
  `downloadFailed`, `downloadRemoved`
- `engineStats` (on every engine event)
- `queuePlansChanged` (when the engine queue changes)
- `speedHistory` (1 Hz sample of aggregate speed)
- `recoveryReport` (startup recovery summary replayed after mount, and after
  a manual `runRecovery`)
- `settingsChanged` and `mediaUpdated` (after the matching IPC writes)

Not emitted yet: `downloadLog`, `logLine`, `schedulerFired`, `themeChanged`.

## Deliberate deviations

- `visual-review.ts` was dropped. It is a dev-only integration with the
  external `@cgrlabs/visual-review-client` package; the Tauri shell has no
  visual-review harness.
- `moth-browser-stub.ts` is kept as a fallback for browser-only previews. It
  only installs when `window.moth` is absent.
- The production CSP lives in `src-tauri/tauri.conf.json`, not in
  `index.html`, so Vite's dev server (React refresh preamble + HMR websocket)
  keeps working.

## Layout notes

`desktop/src-tauri/Cargo.toml` contains an empty `[workspace]` table: the repo
root is a cargo workspace for the engine crates, and this crate is deliberately
standalone. The Tauri crate depends on the engine crates by path:
`moth-core`, `moth-db`, `moth-engine`, `moth-huggingface`, `moth-ingest`,
`moth-media-service`, `moth-net`, `moth-torrent` and `moth-video`.
