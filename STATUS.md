# Status

Updated: 2026-12-18 - sequential streaming fallback for servers that disclose no file
size (chunked responses like codeload); `hf download` command paste, AI job specs,
Hugging Face auth on gated downloads, playlist preview, `moth://` registration,
scheduler/log/theme events and extension media routing; full workspace gate re-run
(739 tests green).

## Milestones

| Milestone | State |
|---|---|
| M0 skeleton and contracts | done |
| M1 foundation crates | done |
| M2 transfer engine + queue + CLI | done |
| M3 feature parity modules | done - media routing integrated |
| M4 UI shell (Tauri + renderer) | nearly done - every invoke channel handled; deep-link handoff pending |
| M5 packaging and legacy data import | done - installers build, legacy import verified |

## Crates

| Crate | State | Tests |
|---|---|---|
| moth-core | types, planner, rate limiter, backoff, plans, queue plans, torrent source parsing, job specs | 221 |
| moth-db | SQLite driver, schema, repositories | 51 |
| moth-net | probe / range / file HTTP transport | 32 |
| moth-engine | writer, checksums, recovery, task, queue, plans, scheduler events, per-download auth, unsized streaming fallback, torrent routing | 88 |
| moth-ingest | loopback ingest + agent API, extension media routing | 41 |
| moth-media | ID3 / MP4 / FLAC / Ogg tags, artwork | 67 |
| moth-huggingface | URL parsing, tree inspection, batch requests, OS-vault auth, hf command parsing | 75 |
| moth-torrent | native librqbit engine | 43 |
| moth-media-service | metadata precedence, artwork, tag writing | 16 |
| moth-video | yt-dlp/ffmpeg pipeline, playlist resolver, validation, helpers | 105 |
| moth-app | `moth download`, `moth serve`, `moth hf`, `moth import` | build |

`cargo test --workspace`: 739 tests passing, re-run 2026-12-18. The desktop shell is its own
workspace and adds 13 tests (`cargo test --lib` in `desktop/src-tauri`). On a 16 GB machine use
`-j 2`: default build parallelism can exhaust memory during test codegen.

## AI job specs

An AI assistant can now be handed a link plus Moth's primer and reply with a JSON
job spec, which the user pastes into the Add dialog. `moth:spec:resolve` re-inspects
the source and previews exactly which files match before `moth:spec:execute`
creates the downloads and optional queue plan; nothing pasted runs blind. The
format (include/exclude/focus globs, options, plans, limits) is documented in
`docs/job-spec.md`, and the primer is served by `moth:spec:primer` /
`moth-core`'s `ai_primer()`. The dialog also accepts a pasted Hugging Face CLI
line (`hf download owner/repo --include ... --local-dir ...`), converted to the
same spec first; `--token` is ignored in favour of the vault token and unknown
flags are rejected.

## Desktop shell (`desktop/`)

Tauri v2 hosting the React renderer with one `moth_dispatch` bridge.
All 77 invoke channels declared in `desktop/src/shared/ipc.ts` are handled (plus
three internal aliases): download lifecycle (add/stage/review/list/get/pause/
resume/cancel/retry/remove), pause-all/resume-all/clear-completed, priority,
speed/upload limit, quota, status, reorder/move, disk rescan + recovery, settings
read+write, engine stats, queue plans, Hugging Face inspect/status/connect/
disconnect/access/download, media metadata get/set, media tag writing, the
`moth-artwork://` protocol with a completion-time media resolve hook, playlist
preview (yt-dlp flat playlist, 500-entry cap, already-downloaded entries marked
from history), AI job spec resolve/execute/primer, torrent file views/selection,
extension install/status/token, window actions, diagnostics, `moth://` protocol
registration/status and app paths/info. Browser-integration calls need the
ingest server running.

Every event in the `ipc.ts` contract is now emitted: download upserted/removed/
progress/finished/failed/log, engine stats, speed history, settings changed, log
line, recovery report, media updated, scheduler fired, theme changed, queue plans
changed. Deep-link *handoff* (a `moth://` URL reaching the running instance) still
needs single-instance support.

The NSIS installer ships the CLI as `moth.exe` next to the app and adds the
install folder to the per-user PATH (removed on uninstall); the MSI ships the CLI
without the PATH hook. `npm run stage-cli` builds and stages the sidecar.

## Proven end to end

- Hard-killed 32 MiB transfer resumed to a byte-identical SHA-256 output.
- `moth serve` loopback agent API against the real engine.
- Real Hugging Face repository inspected; a 3.1 GiB HF file partially downloaded,
  killed and resumed without losing verified chunks; a GitHub release exe
  downloaded fully and verified.
- Desktop exe launches and renders; window sized to the original 1180x660.
- Agent API dogfooded against the real engine: a 2 MiB transfer matched its SHA-256,
  unauthenticated and malformed requests returned clean JSON 4xx errors.
- Hugging Face downloads carry the OS-vault token per request on gated repos
  (in memory only, never in the row); proven with a local server that rejects
  anonymous requests.
- A chunked response with no disclosed size (codeload-style) streamed to a valid
  file through the real CLI and a raw chunked test server.
- GUI parity baseline in `docs/baseline`.
- Windows installers (NSIS + MSI) built; `moth import` migrated a real legacy database
  (19 downloads, 3958 chunks, 30 settings, 18 media rows, zero warnings).

## Remaining

- Deep-link handoff: `moth://` is registered per user, but a launched link starts a
  second process; consuming it in the running instance needs single-instance support.
- Media-page routing covers known page hosts and any URL carrying a media shape; a
  yt-dlp-supported page on an unrecognised host without a shape stays a direct HTTP grab.

- Known limits: v2-only magnets unsupported by librqbit; no live swarm test.

## Open items

- `EngineError` has no structured context field; `Retry-After` is a message hint.
- The `activity` table exists but no ActivityRepository writes it; download log lines
  are event-only today.
- The agent API (`moth serve`) has no written reference in `docs/`; its add response
  reports `fileSize: 0` before the probe, and downloads land in the categorized
  subfolder of `--download-dir`.
- Sequential streaming (servers with no disclosed size) has no resume: a
  pause, cancel or crash restarts that download from byte zero.
- Torrent speed limits are applied at add time only.
