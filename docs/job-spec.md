# Moth job spec

A **job spec** is a small JSON document that describes one or more downloads.
It exists so an AI assistant (or a script) can express a complex grab - "the
safetensors and config from this Hugging Face repo, skip the training folder" -
and the user can paste it into Moth's Add dialog, review it, and run it.

The spec never executes blind: Moth re-inspects the source, intersects the
selection with the files that really exist, and shows the result before any
download row is created.

## Shape

```json
{
  "spec": 1,
  "jobs": [
    {
      "source": "https://huggingface.co/stabilityai/stable-fast-3d/tree/main",
      "select": {
        "include": ["*.safetensors", "config.json"],
        "exclude": ["training/**"],
        "focus": ["model.safetensors"]
      },
      "options": {
        "destination": "models/stable-fast-3d",
        "category": "video",
        "connections": 8,
        "speedLimit": 5242880,
        "scheduledStartAt": 1797523200000
      },
      "plan": {
        "name": "SF3D model pull",
        "mode": "window",
        "strategy": "queueOrder",
        "endAction": "pause",
        "durationMinutes": 120,
        "startsAt": 1797523200000
      }
    }
  ]
}
```

Unknown fields are rejected, so a typo fails loudly instead of being ignored.

## Limits

| Field | Limit |
|---|---|
| `jobs` | 1 - 16 entries |
| selection patterns per list | 64 |
| one pattern | 256 characters |
| `source` | http(s) URL, 4096 characters |
| `destination` | relative path only, 512 characters |
| `connections` | 1 - 32 |
| `speedLimit` | bytes per second, > 0 |
| `plan.durationMinutes` | 1 - 10080 |

`destination` may not be absolute and may not contain `.` or `..` segments; the
engine still contains it inside the configured download directory.

## Selection

`select` applies to Hugging Face repository sources. The file list is what the
inspected folder really contains:

- `include` - when empty every file is eligible; otherwise only matching files.
- `exclude` - removes eligible files.
- `focus` - always selected, even when `include` does not match and `exclude`
  does. Use it for "this file for sure".

Patterns are gitignore-style and case-sensitive:

| Pattern | Matches |
|---|---|
| `*.safetensors` | the basename `*.safetensors` at any depth (no `/` in pattern) |
| `training/**` | everything under `training/` |
| `**/readme.md` | `readme.md` at any depth, including the root |
| `model?.bin` | one character for `?`; `?` never crosses `/` |

A pattern without `/` is matched against the file's basename; otherwise it is
matched against the whole path.

Patterns that match nothing are reported as warnings in the preview - usually a
typo or a folder that was not listed. For files nested deeper than the source
URL's folder, point `source` at that subfolder (or add the exact paths with
`focus`).

A non-Hugging Face `source` is added as a single file; selection patterns are
then ignored with a warning.

## Options

`options` maps onto the same fields as a normal add request: `destination`,
`category`, `connections`, `speedLimit` and `scheduledStartAt` (Unix epoch
milliseconds). A scheduled job waits for its start time; Moth's scheduler
queues it when the time arrives.

`plan` groups every download created by that job into one queue plan: `mode`
(`window` or `focus`), `strategy` (`queueOrder` or `smallestFirst`),
`endAction` (`pause` or `continue`), `durationMinutes` (default 60) and
`startsAt` (default: now).

## For AI assistants

Moth's Add dialog has a **Copy AI instructions** action that copies the primer
returned by `moth:spec:primer` - paste it into the chat together with the link
and the assistant can write a spec for you. The same text is available from the
`ai_primer()` function in `moth-core`.

## Pasting an `hf download` command

The Add dialog (and `moth:spec:resolve` / `moth:spec:execute`) also accept a
Hugging Face CLI line, so a command copied from HF docs or a browser works:

```
hf download stabilityai/stable-fast-3d --include "*.safetensors" --exclude "*.bin" --local-dir models/sf3d
huggingface-cli download owner/repo file.safetensors config.json --revision main
```

It is converted into a job spec before anything runs: the repo id becomes the
`source`, `--include` / `--exclude` become selection patterns, positional files
become `focus` entries, `--revision` pins the tree and `--repo-type` picks
model, dataset or space. A relative `--local-dir` becomes the destination; an
absolute one is ignored with a warning (files stay inside Moth's download
folder). `--token` is ignored - Moth uses the token stored in Windows
Credential Manager - and unknown flags are rejected instead of guessed at.

