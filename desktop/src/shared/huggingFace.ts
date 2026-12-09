/**
 * Hugging Face URL parsing and metadata vocabulary shared by the main process,
 * renderer, and agent CLI. No network access here — this is pure logic.
 */

export type HuggingFaceRepoKind = 'model' | 'dataset'

export interface HuggingFaceRepoRef {
  kind: HuggingFaceRepoKind
  owner: string
  repo: string
  revision: string
  treePath: string
  sourceUrl: string
}

export interface HuggingFaceFile {
  path: string
  name: string
  size: number
  extension: string
  storage: 'git' | 'lfs' | 'xet'
  lfsOid: string | null
  xetHash: string | null
  /** Inferred from the filename or size, never presented as provider truth. */
  quantization: string | null
  shard: { index: number; total: number } | null
  /** Snapshot diff against a saved repo; absent outside a saved context. */
  diff?: HuggingFaceDiffStatus
}

export type HuggingFaceDiffStatus = 'new' | 'changed' | 'missing' | 'known'

export interface HuggingFaceDiffCounts {
  new: number
  changed: number
  missing: number
  known: number
  total: number
}

export interface HuggingFaceSavedRepoSummary {
  id: string
  ref: HuggingFaceRepoRef
  title: string
  createdAt: number
  updatedAt: number
  lastInspectedAt: number | null
  selectedPaths: string[]
  counts: HuggingFaceDiffCounts
}

export interface HuggingFaceFolder {
  path: string
  name: string
}

export interface HuggingFaceAuthStatus {
  connected: boolean
  username: string | null
  tokenType: string | null
  validatedAt: number | null
  /** False when the OS vault was unavailable and the token is memory-only. */
  persisted: boolean
  message: string | null
}

export interface HuggingFaceAccessResult {
  allowed: boolean
  message: string
}

export interface HuggingFaceInspection {
  ref: HuggingFaceRepoRef
  title: string
  gated: boolean
  files: HuggingFaceFile[]
  folders: HuggingFaceFolder[]
  truncated: boolean
  totalSize: number
  fetchedAt: number
  note: string | null
  /** Snapshot context when this repo is saved locally. */
  saved?: HuggingFaceSavedRepoSummary | null
}

export type HuggingFacePreset = 'all' | 'weights' | 'configs' | 'data' | 'small'

const SAFE_SEGMENT = /^[A-Za-z0-9._~!'()*+,;=@-]+$/

function isHuggingFaceHost(host: string): boolean {
  const value = host.toLowerCase().replace(/\.$/, '')
  return value === 'huggingface.co' || value === 'www.huggingface.co'
}

/** Parses /owner/repo, /datasets/owner/repo, and tree/resolve/blob URLs. */
export function parseHuggingFaceUrl(raw: string): HuggingFaceRepoRef | null {
  // URL normalisation removes literal `..` segments before pathname is read,
  // so reject them in the raw text first.
  const rawPath = raw.split(/[?#]/)[0] ?? ''
  if (/(^|\/)(\.{1,2}|%2e{1,2})(\/|$)/i.test(rawPath)) return null
  let url: URL
  try {
    url = new URL(raw.trim())
  } catch {
    return null
  }
  if (url.protocol !== 'http:' && url.protocol !== 'https:') return null
  if (!isHuggingFaceHost(url.hostname)) return null

  const segments = url.pathname.split('/').filter(Boolean)
  let kind: HuggingFaceRepoKind = 'model'
  let cursor = 0
  if (segments[0] === 'datasets' || segments[0] === 'models') {
    kind = segments[0] === 'datasets' ? 'dataset' : 'model'
    cursor = 1
  }
  const owner = segments[cursor]
  const repo = segments[cursor + 1]
  if (!owner || !repo || !SAFE_SEGMENT.test(owner) || !SAFE_SEGMENT.test(repo)) return null

  let revision = 'main'
  let treePath = ''
  const marker = segments[cursor + 2]
  if (marker === 'tree' || marker === 'resolve' || marker === 'blob') {
    const suppliedRevision = segments[cursor + 3]
    if (suppliedRevision && SAFE_SEGMENT.test(suppliedRevision)) revision = suppliedRevision
    treePath = segments.slice(cursor + 4).join('/')
  }
  if (!SAFE_SEGMENT.test(revision)) return null
  if (treePath && !treePath.split('/').every((part) =>
    part !== '.' && part !== '..' && SAFE_SEGMENT.test(part)
  )) return null

  return { kind, owner, repo, revision, treePath, sourceUrl: url.href }
}

/** Canonical repo URL for the parsed revision and folder. */
export function huggingFaceRepoUrl(ref: HuggingFaceRepoRef): string {
  const base = `https://huggingface.co/${ref.kind === 'dataset' ? 'datasets/' : ''}${ref.owner}/${ref.repo}`
  return ref.treePath
    ? `${base}/tree/${encodeURIComponent(ref.revision)}/${ref.treePath.split('/').map(encodeURIComponent).join('/')}`
    : `${base}/tree/${encodeURIComponent(ref.revision)}`
}

/** Canonical resolve URL pinned to a revision; never a signed CDN URL. */
export function huggingFaceFileUrl(ref: HuggingFaceRepoRef, path: string): string {
  const parts = path.split('/').filter(Boolean).map(encodeURIComponent)
  if (parts.length === 0) throw new Error('A Hugging Face file path is required')
  return `https://huggingface.co/${ref.kind === 'dataset' ? 'datasets/' : ''}${ref.owner}/${ref.repo}/resolve/${encodeURIComponent(ref.revision)}/${parts.join('/')}`
}

export function huggingFaceApiBase(ref: HuggingFaceRepoRef): string {
  return `https://huggingface.co/api/${ref.kind === 'dataset' ? 'datasets' : 'models'}/${ref.owner}/${ref.repo}`
}

export function inferQuantization(name: string): string | null {
  const match = /\b(IQ\d+_[A-Z0-9]+|Q\d+_[A-Z0-9]+|Q\d+_K|Q\d+|F16|F32|BF16)\b/i.exec(name)
  return match?.[1]?.toUpperCase() ?? null
}

export function inferShard(path: string): { index: number; total: number } | null {
  const match = /(\d+)-of-(\d+)/i.exec(path.split('/').pop() ?? '')
  if (!match) return null
  const index = Number(match[1])
  const total = Number(match[2])
  if (!Number.isInteger(index) || !Number.isInteger(total) || index < 1 || total < 1 || index > total) return null
  return { index, total }
}

const WEIGHT_EXTENSIONS = new Set(['gguf', 'safetensors', 'bin', 'pt', 'pth', 'onnx', 'mlmodel', 'h5', 'tflite'])
const CONFIG_EXTENSIONS = new Set(['json', 'jsonl', 'md', 'txt', 'yaml', 'yml', 'model', 'vocab', 'tiktoken'])
const DATA_EXTENSIONS = new Set(['parquet', 'csv', 'tsv', 'arrow', 'jsonl', 'ndjson'])

export function matchesHuggingFacePreset(preset: HuggingFacePreset, file: HuggingFaceFile): boolean {
  if (preset === 'all') return true
  if (preset === 'small') return file.size <= 100 * 1024 * 1024
  if (preset === 'weights') return WEIGHT_EXTENSIONS.has(file.extension) || file.quantization !== null
  if (preset === 'configs') return CONFIG_EXTENSIONS.has(file.extension)
  return DATA_EXTENSIONS.has(file.extension)
}
