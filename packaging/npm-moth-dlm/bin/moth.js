#!/usr/bin/env node
// Thin launcher for the Moth CLI: finds the native `moth` binary and runs it
// with the same arguments and the same stdio, then mirrors its exit code.
//
// Resolution order:
//   1. MOTH_BINARY (an explicit path to the CLI executable)
//   2. a binary staged in native/<platform>-<arch>/ next to this package
//   3. `moth` on PATH (installed desktop app or a manual install)
'use strict'

const { spawnSync } = require('node:child_process')
const fs = require('node:fs')
const path = require('node:path')

function resolveBinary() {
  if (process.env.MOTH_BINARY) return process.env.MOTH_BINARY
  const exe = process.platform === 'win32' ? 'moth.exe' : 'moth'
  const staged = path.join(
    __dirname,
    '..',
    'native',
    `${process.platform}-${process.arch}`,
    exe
  )
  if (fs.existsSync(staged)) return staged
  return exe // PATH lookup
}

const binary = resolveBinary()
const result = spawnSync(binary, process.argv.slice(2), { stdio: 'inherit' })
if (result.error) {
  console.error(`moth: could not run ${binary}: ${result.error.message}`)
  console.error(
    'Install Moth Download Manager (or stage the CLI binary) and try again, ' +
      'or point MOTH_BINARY at the moth executable.'
  )
  process.exit(127)
}
process.exit(result.status ?? 1)
