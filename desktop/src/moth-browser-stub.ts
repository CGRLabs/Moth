/**
 * Visual Review frames this renderer without Electron's preload, and the
 * "Open in browser" fallback runs it as a top-level page. In both cases
 * `window.moth` is missing and the app crashed before rendering anything —
 * a blank white page. Install the read-only fixture whenever preload did not
 * run. The real Electron app sets `window.moth` before renderer scripts, so
 * its context-isolated bridge is never overwritten.
 */
const settings = {
  downloadDirectory: "D:/Downloads",
  categoryFolders: {},
  autoCategorize: true,
  globalSpeedLimit: null,
  maxConcurrentDownloads: 4,
  defaultConnections: 8,
  chunkSize: 1048576,
  maxRetries: 3,
  verifyChecksums: true,
  autoStartDownloads: false,
  minimizeToTray: false,
  closeToTray: false,
  notificationsEnabled: true,
  notifyOnDownloadComplete: true,
  theme: "graphite",
  layout: "moth",
  accentColor: "#8b5cf6",
  logLevel: "info",
  confirmOnRemove: true,
  maxSpeedHistoryPoints: 120,
  browserIntegration: false,
  huggingFaceIntegration: true,
  ingestPort: 7878,
  ingestToken: "0".repeat(64),
  watchDownloadFolder: false,
  writeMediaTags: false,
  readEmbeddedTags: true,
  helperDir: "D:/tmp",
  ytDlpVersion: "dev",
  ffmpegVersion: "dev",
};

const stats = {
  totalSpeed: 0,
  activeDownloads: 0,
  queuedDownloads: 0,
  completedDownloads: 0,
  failedDownloads: 0,
  globalSpeedLimit: null,
  sessionBytes: 0,
  uptimeMs: 0,
};

const ingestInfo = { enabled: false, port: 7878, token: "0".repeat(64) };
const appInfo = { version: "0.1.0-dev", platform: "win32", electronVersion: "dev" };
const paths = { downloadDirectory: "D:/Downloads", helperDir: "D:/tmp" };
const diskUsage = { freeBytes: 0, totalBytes: 0 };
const extensionStatus = { installed: false };
const huggingFaceStatus = {
  connected: false,
  username: null,
  tokenType: null,
  validatedAt: null,
  persisted: false,
  message: null
};
const huggingFaceInspection = {
  ref: { kind: "dataset", owner: "Vyber07", repo: "cyber-security", revision: "main", treePath: "", sourceUrl: "https://huggingface.co/datasets/Vyber07/cyber-security" },
  title: "Vyber07/cyber-security",
  gated: true,
  files: [
    { path: "CyberSec-Dataset_escaped.jsonl", name: "CyberSec-Dataset_escaped.jsonl", size: 195078189, extension: "jsonl", storage: "xet", lfsOid: null, xetHash: "fixture", quantization: null, shard: null },
    { path: "220426-CyberSec-Dataset_escaped.jsonl", name: "220426-CyberSec-Dataset_escaped.jsonl", size: 431000000, extension: "jsonl", storage: "xet", lfsOid: null, xetHash: "fixture", quantization: null, shard: null },
    { path: "README.md", name: "README.md", size: 11300, extension: "md", storage: "git", lfsOid: null, xetHash: null, quantization: null, shard: null }
  ],
  folders: [{ path: "web-security", name: "web-security" }, { path: "malware", name: "malware" }],
  truncated: false,
  totalSize: 637091489,
  fetchedAt: Date.now(),
  note: "Metadata is visible. Accept the conditions on Hugging Face, then hand off with the browser extension."
};

const specPrimer = `Moth job spec: paste this JSON into Moth's Add dialog to queue a batch of downloads; "spec" is the format version (1) and each entry in "jobs" is one download.

Every job needs an http(s) "source"; optional "select" filters the files inside it with glob lists (include, exclude, focus): * stops at "/", ** crosses folders, ? is one character, and a pattern without "/" matches a file name at any depth.

Example:
{"spec":1,"jobs":[{"source":"https://huggingface.co/stabilityai/stable-fast-3d/tree/main","select":{"include":["*.safetensors","config.json"],"exclude":["training/**"],"focus":["model.safetensors"]},"options":{"destination":"models/stable-fast-3d","connections":8,"speedLimit":5242880},"plan":{"name":"SF3D model","mode":"window","durationMinutes":120}}]}`;

const specResolveResult = {
  jobs: [
    {
      source: "https://huggingface.co/datasets/Vyber07/cyber-security",
      title: "Vyber07/cyber-security",
      repoUrl: "https://huggingface.co/datasets/Vyber07/cyber-security",
      selected: ["CyberSec-Dataset_escaped.jsonl", "220426-CyberSec-Dataset_escaped.jsonl"],
      selectedCount: 2,
      totalBytes: 626078189,
      unmatchedInclude: ["*.safetensors"],
      unmatchedFocus: [],
      excludedCount: 1,
      truncated: false,
      planName: "Night queue",
      warnings: ["README.md was excluded by the spec"]
    }
  ],
  warnings: []
};

const specExecuteResult = {
  downloads: [
    {
      id: "fixture-spec-1",
      filename: "CyberSec-Dataset_escaped.jsonl",
      fileSize: 195078189,
      acceptRanges: true
    }
  ],
  plans: []
};

const invoke = new Proxy({}, {
  get: (_target, key) => {
    if (key === "listDownloads" || key === "listQueuePlans") {
      return () => Promise.resolve([]);
    }
    if (key === "getSettings") return () => Promise.resolve(settings);
    if (key === "getStats") return () => Promise.resolve(stats);
    if (key === "getIngestInfo") return () => Promise.resolve(ingestInfo);
    if (key === "getAppInfo") return () => Promise.resolve(appInfo);
    if (key === "getPaths") return () => Promise.resolve(paths);
    if (key === "getDiskUsage") return () => Promise.resolve(diskUsage);
    if (key === "getExtensionStatus") return () => Promise.resolve(extensionStatus);
    if (key === "inspectHuggingFace") return () => Promise.resolve(huggingFaceInspection);
    if (key === "downloadHuggingFace") return () => Promise.resolve({ downloads: [], plans: [] });
    if (key === "getHuggingFaceStatus") return () => Promise.resolve(huggingFaceStatus);
    if (key === "connectHuggingFace") return () => Promise.resolve(huggingFaceStatus);
    if (key === "disconnectHuggingFace") return () => Promise.resolve(huggingFaceStatus);
    if (key === "checkHuggingFaceAccess") return () => Promise.resolve({ allowed: false, message: "Gated repository" });
    if (key === "openHuggingFaceTokenPage" || key === "openHuggingFaceRepo") return () => Promise.resolve();
    if (key === "resolveSpec") return () => Promise.resolve(specResolveResult);
    if (key === "executeSpec") return () => Promise.resolve(specExecuteResult);
    if (key === "getSpecPrimer") return () => Promise.resolve(specPrimer);
    return () => Promise.resolve(undefined);
  },
});

const on = new Proxy({}, {
  get: () => () => () => {},
});

const moth = {
  invoke,
  on,
  reportDiagnostic: () => {},
  platform: "win32",
};

if (!window.moth) {
  console.warn("[Moth] Electron preload bridge is absent; using a read-only browser fixture.");
  Object.assign(window, { moth });
}
