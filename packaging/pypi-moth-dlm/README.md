# moth-dlm (PyPI)

Thin Python console wrapper for the **Moth Download Manager** CLI. It does not
reimplement anything - it locates the native `moth` binary and forwards every
argument to it.

```sh
pipx install moth-dlm
moth dl https://example.com/file.zip -o file.zip
moth hf https://huggingface.co/owner/repo/tree/main
```

## Where the binary comes from

Resolution order:

1. `MOTH_BINARY` - explicit path to the CLI executable.
2. `moth_dlm/native/<platform>-<arch>/moth[.exe]` staged inside the wheel.
3. `moth` on `PATH` (from an installed Moth Download Manager).

## Staging a binary before building the wheel

```powershell
cargo build -p moth-app --release
New-Item -ItemType Directory -Force moth_dlm\native\win32-x64
Copy-Item ..\..\target\release\moth-app.exe moth_dlm\native\win32-x64\moth.exe
python -m build
```

Binaries are never committed (`moth_dlm/native/` is ignored).
