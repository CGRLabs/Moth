# Resume Moth Rust work.
#
# Prints the current milestone and next actions, then runs the build/test gate.
# Use this after any interruption: the durable memory is PLAN/STATUS/DECISIONS,
# not the chat session.

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

Write-Host '=== STATUS ===' -ForegroundColor Cyan
Get-Content (Join-Path $root 'STATUS.md') | Select-Object -First 40
Write-Host ''
Write-Host '=== GATE: cargo build ===' -ForegroundColor Cyan
cargo build
Write-Host '=== GATE: cargo test ===' -ForegroundColor Cyan
cargo test --workspace
Write-Host ''
Write-Host 'Gate finished. Continue from "Remaining" / "Open items" in STATUS.md.' -ForegroundColor Green
