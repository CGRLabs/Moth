/**
 * Stages the Moth CLI (crate `moth-app`, binary `moth-app`) as a Tauri
 * external binary ("sidecar") so the desktop installer can ship `moth.exe`
 * next to the app.
 *
 * Tauri's externalBin naming rule: every entry in `bundle.externalBin`
 * (here "binaries/moth") must exist as
 * `src-tauri/binaries/moth-<target-triple>[.exe]`.
 *
 * Usage (from desktop/):
 *   npm run stage-cli
 *
 * Environment:
 *   MOTH_TARGET_TRIPLE  Override the resolved host triple (e.g. when staging
 *                       a cross-built binary).
 *   MOTH_CLI_BINARY     Copy this CLI binary instead of running cargo (useful
 *                       for cross builds and CI).
 *
 * Node stdlib only: no npm dependencies.
 */

import { spawnSync } from 'node:child_process'
import { copyFileSync, existsSync, mkdirSync, statSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const SCRIPT_DIR = dirname(fileURLToPath(import.meta.url))
const DESKTOP_ROOT = resolve(SCRIPT_DIR, '..')
const REPO_ROOT = resolve(DESKTOP_ROOT, '..')
const BINARIES_DIR = join(DESKTOP_ROOT, 'src-tauri', 'binaries')

/** Resolves the Rust target triple for the host (or MOTH_TARGET_TRIPLE). */
function resolveTargetTriple() {
  const override = process.env['MOTH_TARGET_TRIPLE']
  if (override) {
    return override
  }
  const platform = process.platform
  const arch = process.arch
  if (platform === 'win32' && arch === 'x64') return 'x86_64-pc-windows-msvc'
  if (platform === 'win32' && arch === 'arm64') return 'aarch64-pc-windows-msvc'
  if (platform === 'darwin' && arch === 'x64') return 'x86_64-apple-darwin'
  if (platform === 'darwin' && arch === 'arm64') return 'aarch64-apple-darwin'
  if (platform === 'linux' && arch === 'x64') return 'x86_64-unknown-linux-gnu'
  if (platform === 'linux' && arch === 'arm64') return 'aarch64-unknown-linux-gnu'
  throw new Error(
    `Unsupported host ${platform}/${arch}; set MOTH_TARGET_TRIPLE to the Rust target triple.`,
  )
}

/** Builds (or reuses) the CLI and returns the path to the built binary. */
function buildCli() {
  const override = process.env['MOTH_CLI_BINARY']
  if (override) {
    const source = resolve(override)
    if (!existsSync(source)) {
      throw new Error(`MOTH_CLI_BINARY does not exist: ${source}`)
    }
    console.log(`[stage-cli] using MOTH_CLI_BINARY: ${source}`)
    return source
  }

  console.log(`[stage-cli] cargo build -p moth-app --release (cwd: ${REPO_ROOT})`)
  const result = spawnSync('cargo', ['build', '-p', 'moth-app', '--release'], {
    cwd: REPO_ROOT,
    stdio: 'inherit',
  })
  if (result.error) {
    throw new Error(`failed to run cargo: ${result.error.message}`)
  }
  if (result.status !== 0) {
    throw new Error(`cargo build failed with exit code ${result.status}`)
  }

  const releaseDir = join(REPO_ROOT, 'target', 'release')
  const candidates = [join(releaseDir, 'moth-app.exe'), join(releaseDir, 'moth-app')]
  const built = candidates.find((candidate) => existsSync(candidate))
  if (!built) {
    throw new Error(`cargo reported success but no CLI binary was found in ${releaseDir}`)
  }
  return built
}

function main() {
  const triple = resolveTargetTriple()
  // The staged file's extension follows the *target* platform, matching what
  // Tauri looks for on that platform.
  const suffix = triple.includes('windows') ? '.exe' : ''
  const staged = join(BINARIES_DIR, `moth-${triple}${suffix}`)

  const source = buildCli()
  mkdirSync(BINARIES_DIR, { recursive: true })
  copyFileSync(source, staged)

  const size = statSync(staged).size
  console.log(`[stage-cli] staged ${staged} (${size} bytes) from ${source}`)
}

try {
  main()
} catch (error) {
  console.error(`[stage-cli] ${error instanceof Error ? error.message : error}`)
  process.exitCode = 1
}
