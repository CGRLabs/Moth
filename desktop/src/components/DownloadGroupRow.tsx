/**
 * Collapsible folder row for a download group.
 *
 * Presentation only: the engine still owns one task per file, so expanding the
 * folder reveals the ordinary DownloadRow for each member with their own
 * controls. The heading aggregates progress so a collapsed repo still shows
 * whether it is moving.
 */

import { useState } from 'react'
import type { DownloadSnapshot } from '@shared/types.js'
import { summarizeDownloadGroup, type DownloadGroupKind } from '@shared/downloadGroups.js'
import { formatBytes, formatRate } from '../lib/format.js'
import { IconChevronDown, IconFolder } from './Icons.js'

interface Props {
  label: string
  kind: DownloadGroupKind
  downloads: DownloadSnapshot[]
  renderDownload: (download: DownloadSnapshot) => React.ReactElement
}

export function DownloadGroupRow({
  label,
  kind,
  downloads,
  renderDownload
}: Props): React.ReactElement {
  const [expanded, setExpanded] = useState(false)
  const summary = summarizeDownloadGroup(downloads)

  const percent = Math.min(100, Math.max(0, summary.fraction * 100))
  const hasKnownSize = summary.totalBytes > 0
  const percentText = hasKnownSize
    ? percent >= 99.95
      ? '100'
      : percent < 10
        ? percent.toFixed(1)
        : percent.toFixed(0)
    : `${summary.completed}/${summary.files}`

  const inFlight = summary.active > 0
  const allDone = summary.files > 0 && summary.completed === summary.files
  const anyFailed = summary.failed > 0

  const meta = [
    `${summary.files} file${summary.files === 1 ? '' : 's'}`,
    summary.active > 0 ? `${summary.active} active` : null,
    summary.waiting > 0 ? `${summary.waiting} waiting` : null,
    summary.completed > 0 ? `${summary.completed} done` : null,
    summary.failed > 0 ? `${summary.failed} failed` : null,
    summary.speed > 0 ? formatRate(summary.speed) : null
  ]
    .filter(Boolean)
    .join(' · ')

  return (
    <section className="relative border-b border-line">
      <span
        aria-hidden
        className={[
          'absolute inset-y-0 left-0 w-[3px] transition-colors',
          anyFailed && !inFlight
            ? 'bg-[color:var(--color-bad)]'
            : inFlight
              ? 'bg-[color:var(--color-brand-500)]'
              : allDone
                ? 'bg-[color:var(--color-ok)]'
                : 'bg-transparent'
        ].join(' ')}
      />
      <button
        type="button"
        aria-expanded={expanded}
        onClick={() => setExpanded((value) => !value)}
        className={[
          'flex w-full items-center gap-3 px-4 py-2.5 text-left transition-colors',
          expanded ? 'bg-[color:var(--surface-2)]' : 'hover:bg-[color:var(--surface-3)]/50'
        ].join(' ')}
      >
        <span className="grid size-8 shrink-0 place-items-center rounded-lg bg-[color:var(--surface-3)] text-ink-2">
          <IconFolder size={16} />
        </span>

        <span className="min-w-0 flex-1">
          <span className="flex items-center gap-2">
            <span className="truncate text-[13.5px] font-medium text-ink" title={label}>
              {label}
            </span>
            <span className="shrink-0 rounded border border-line px-1 py-px text-[10px] font-semibold uppercase tracking-wide text-muted">
              {kind === 'huggingface-dataset' ? 'dataset' : 'model'}
            </span>
          </span>
          <span className="mt-0.5 block truncate text-[11.5px] text-muted">{meta}</span>
          <span className="bar mt-1.5 block">
            <span className="bar-fill block" style={{ width: `${percent}%` }} />
          </span>
        </span>

        <span className="hidden w-24 shrink-0 text-right sm:block">
          <span className="block font-mono text-[13px] font-semibold tabular-nums text-ink-2">
            {percentText}
            {hasKnownSize ? '%' : ''}
          </span>
          <span className="block font-mono text-[10.5px] tabular-nums text-muted">
            {formatBytes(summary.downloadedBytes)}
          </span>
        </span>

        <IconChevronDown
          size={14}
          className={`shrink-0 text-muted transition-transform duration-200 ${expanded ? 'rotate-180' : ''}`}
        />
      </button>

      {expanded ? (
        <div className="border-t border-line/60 bg-[color:var(--surface-2)]/40 pl-3">
          {downloads.map((download) => renderDownload(download))}
        </div>
      ) : null}
    </section>
  )
}
