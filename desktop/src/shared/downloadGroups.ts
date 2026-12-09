/**
 * Presentation grouping for the download library.
 *
 * A Hugging Face repo handoff is staged as one download per file, which is
 * correct for the engine — every file is an independent resumable transfer —
 * but a 30-file repo then buries the rest of the list. Files that belong to
 * the same repository are collapsed under one folder heading in the UI.
 *
 * Group identity is derived from the canonical resolve URL rather than a
 * persisted batch id: the URL is already durable on the row, so grouping
 * survives restarts and naturally merges separate handoffs of the same repo.
 * Display only — nothing here changes scheduling or transfer state.
 */

import { parseHuggingFaceUrl } from './huggingFace.js'

export type DownloadGroupKind = 'huggingface-model' | 'huggingface-dataset'

export interface DownloadGroupDescriptor {
  /** Stable identity for React keys and merging. */
  key: string
  /** Human label for the folder heading. */
  label: string
  kind: DownloadGroupKind
}

/** The minimum a row must expose to be grouped. */
export interface GroupableDownload {
  id: string
  url: string
}

export type DownloadListItem<T extends GroupableDownload> =
  | { type: 'single'; download: T }
  | { type: 'group'; group: DownloadGroupDescriptor; downloads: T[] }

/** The fields a folder heading aggregates; a full snapshot satisfies this. */
export interface GroupSummaryDownload {
  status: string
  fileSize: number
  downloadedBytes: number
  speed?: number
}

export interface DownloadGroupSummary {
  files: number
  totalBytes: number
  downloadedBytes: number
  /** 0..1 by bytes; 0 when no member has disclosed a size yet. */
  fraction: number
  speed: number
  /** In flight: connecting, downloading or verifying. */
  active: number
  /** Queued, scheduled, paused or waiting in review. */
  waiting: number
  completed: number
  failed: number
}

/** A folder with a single member cannot collapse, so it stays a plain row. */
const GROUP_MIN_FILES = 2
const WAITING_STATUSES = new Set(['review', 'queued', 'paused', 'scheduled'])
const ACTIVE_STATUSES = new Set(['connecting', 'downloading', 'verifying'])

/** Describes the folder a download belongs in, or null for a standalone row. */
export function downloadGroupForUrl(url: string): DownloadGroupDescriptor | null {
  const ref = parseHuggingFaceUrl(url)
  if (!ref) return null
  return {
    key: `huggingface:${ref.kind}:${ref.owner}/${ref.repo}`,
    label: `${ref.owner}/${ref.repo}`,
    kind: ref.kind === 'dataset' ? 'huggingface-dataset' : 'huggingface-model'
  }
}

/**
 * Folds a flat list into single rows and folder groups, preserving input
 * order: a folder appears where its first member did.
 */
export function buildDownloadListItems<T extends GroupableDownload>(
  downloads: readonly T[]
): DownloadListItem<T>[] {
  const items: DownloadListItem<T>[] = []
  const groupIndex = new Map<string, number>()

  for (const download of downloads) {
    const descriptor = downloadGroupForUrl(download.url)
    if (!descriptor) {
      items.push({ type: 'single', download })
      continue
    }
    const index = groupIndex.get(descriptor.key)
    if (index === undefined) {
      groupIndex.set(descriptor.key, items.length)
      items.push({ type: 'group', group: descriptor, downloads: [download] })
      continue
    }
    const existing = items[index]
    if (existing?.type === 'group') existing.downloads.push(download)
  }

  return items.flatMap((item) =>
    item.type === 'group' && item.downloads.length < GROUP_MIN_FILES
      ? item.downloads.map((download) => ({ type: 'single' as const, download }))
      : [item]
  )
}

/** Aggregate progress for a folder heading. */
export function summarizeDownloadGroup(
  downloads: readonly GroupSummaryDownload[]
): DownloadGroupSummary {
  let totalBytes = 0
  let downloadedBytes = 0
  let speed = 0
  let active = 0
  let waiting = 0
  let completed = 0
  let failed = 0

  for (const download of downloads) {
    // Unknown size (0) must not dilute the percentage of files that do have one.
    const size = Number.isFinite(download.fileSize) && download.fileSize > 0 ? download.fileSize : 0
    const written = Number.isFinite(download.downloadedBytes)
      ? Math.max(0, download.downloadedBytes)
      : 0
    totalBytes += size
    downloadedBytes += size > 0 ? Math.min(written, size) : written

    const rate = download.speed ?? 0
    if (Number.isFinite(rate) && rate > 0) speed += rate

    if (download.status === 'completed') completed += 1
    else if (download.status === 'failed') failed += 1
    else if (ACTIVE_STATUSES.has(download.status)) active += 1
    else if (WAITING_STATUSES.has(download.status)) waiting += 1
  }

  return {
    files: downloads.length,
    totalBytes,
    downloadedBytes,
    fraction: totalBytes > 0 ? Math.min(1, downloadedBytes / totalBytes) : 0,
    speed,
    active,
    waiting,
    completed,
    failed
  }
}
