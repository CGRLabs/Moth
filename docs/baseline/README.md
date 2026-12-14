# GUI parity baseline

Screenshots of the earlier TypeScript Moth Download Manager (v1.0.0), captured from a seeded
throwaway profile. They are the visual reference for the desktop UI. Compare view by view,
not pixel by pixel: layout, hierarchy, states and labels should agree.

| File | View |
|---|---|
| `queue.png` | Main queue with rows in every status |
| `flow.png` | Flow mode (WAN gateway + transfer branches) |
| `huggingface.png` | Hugging Face landing view |
| `huggingface-inspected.png` | Hugging Face after inspecting `google-bert/bert-base-uncased` |
| `plans.png` | Download plans view |
| `files.png` | Downloaded files view |

Regenerate from a `Moth-DL` checkout (not present in this workspace):

```powershell
npm run build
node scripts/shot.mjs '..\Moth-Rust\docs\baseline\queue.png' --seed
$env:MOTH_SCREENSHOT_EVAL = '...js that clicks the wanted view...'
node scripts/shot.mjs '..\Moth-Rust\docs\baseline\flow.png' --seed
```

`MOTH_SCREENSHOT_EVAL` is a dev-only hook in the screenshot path: it runs a snippet in the
loaded renderer before capture (used to open Flow, Hugging Face, plans and files).
