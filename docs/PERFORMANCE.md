# Measured footprint

Numbers measured on Windows 11 x64, comparing the Node/Electron edition with the
Rust/Tauri edition of Moth Download Manager. Single snapshots - re-run before
quoting them in marketing material.

| | Node / Electron | Rust / Tauri |
|---|---|---|
| Installed size | 420 MB | 29.3 MB |
| Installer | ~420 MB (win-unpacked) | 7.6 MiB NSIS / 11.2 MiB MSI |
| RAM while running | 418 MB across 4 processes | 372 MB total: 41 MB Rust backend + 331 MB WebView2 |
| Bundled runtime | Chromium + Node per app | none: OS WebView2 + a small native binary |

Reading the numbers honestly:

- **Size** is the headline: roughly 14x smaller installed, and an installer under
  8 MiB instead of hundreds of megabytes.
- **RAM** is a modest win, not a dramatic one (~11%). Both editions render the
  same React UI inside a Chromium-class webview, which dominates memory. What
  Rust removes is the Node layer and the bundled browser runtime.
- **Backend footprint** is the cleanest per-process claim: ~41 MB idle for the
  Rust backend versus 418 MB for the whole Electron app.
- WebView2 is a shared Windows runtime; UI memory is comparable between the two.

Transfer throughput has not been benchmarked head-to-head yet, so no speed claim
is made here.

## Architecture portability

The Rust edition has no bundled native sidecar: BitTorrent runs in-process on a
pure-Rust engine, so the codebase can target Windows on ARM64 (given the MSVC
ARM64 toolchain). The Electron edition ships a Windows x64 Transmission daemon,
which ties it to x64.
