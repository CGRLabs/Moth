# moth-dlm (npm)

Thin npm launcher for the **Moth Download Manager** CLI. It does not contain a
second implementation - it finds the native `moth` binary and forwards every
argument to it.

```sh
npx moth-dlm dl https://example.com/file.zip -o file.zip
npx moth-dlm hf https://huggingface.co/owner/repo/tree/main
npx moth-dlm serve --port 24678
```

## Where the binary comes from

Resolution order:

1. `MOTH_BINARY` - explicit path to the CLI executable.
2. `native/<platform>-<arch>/moth[.exe]` staged inside this package.
3. `moth` on `PATH` (from an installed Moth Download Manager).

If none is found the launcher exits with code 127 and a message.

## Staging a binary before publishing

Copy the built CLI next to the launcher, then `npm publish`:

```powershell
cargo build -p moth-app --release
New-Item -ItemType Directory -Force native\win32-x64
Copy-Item ..\..\target\release\moth-app.exe native\win32-x64\moth.exe
```

Binaries are never committed (`native/**` is ignored); only the launcher is.
