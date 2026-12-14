/**
 * Bottom live bar.
 *
 * The mockup-direction readout: total speed, active connections, free disk.
 * Aggregate counts stay here too (sole owner), with session totals kept
 * compact on the right.
 */

import type { EngineStats } from '@shared/types.js'
import { formatBytes, formatDuration, formatRate } from '../lib/format.js'
import type { CompletionNotice, Toast } from '../hooks/useMothStore.js'
import { IconAlert, IconCheck, IconClock, IconClose } from './Icons.js'

interface StatusProps {
  stats: EngineStats | null
  version: string
  activeConnections: number
  /** Free bytes on the download volume, or `null` when unknown. */
  freeBytes: number | null
  onOpenLogs: () => void
}

export function StatusBar({ stats, version, activeConnections, freeBytes, onOpenLogs }: StatusProps): React.ReactElement {
  const active = stats?.activeDownloads ?? 0
  const queued = stats?.queuedDownloads ?? 0
  const completed = stats?.completedDownloads ?? 0
  const failed = stats?.failedDownloads ?? 0

  return (
    <footer className="flex h-9 shrink-0 items-center gap-2.5 border-t border-line bg-[color:var(--surface-2)] px-3 text-[11.5px] text-muted sm:gap-3">
      {stats?.globalSpeedLimit ? (
        <span className="font-mono tabular-nums text-[color:var(--color-info)]">
          cap {formatRate(stats.globalSpeedLimit)}
        </span>
      ) : null}
      {stats?.globalSpeedLimit ? <Divider /> : null}
      <Stat label="connections" value={activeConnections} />
      <Stat label="active" value={active} />
      <Stat label="queued" value={queued} />
      <Stat label="completed" value={completed} tone="ok" />
      {failed > 0 ? <Stat label="failed" value={failed} tone="bad" /> : null}

      <Divider />
      <span className="font-mono tabular-nums" title="Free space on the download volume">
        {freeBytes === null ? 'disk —' : `${formatBytes(freeBytes, 0)} free`}
      </span>
      <span className="hidden font-mono tabular-nums md:inline">
        {formatBytes(stats?.sessionBytes ?? 0)} this session
      </span>

      <div className="ml-auto flex items-center gap-3">
        {stats ? (
          <span className="hidden font-mono tabular-nums sm:inline" title="Engine uptime">
            up {formatDuration(Math.floor(stats.uptimeMs / 1000))}
          </span>
        ) : null}
        <button
          type="button"
          onClick={onOpenLogs}
          className="rounded px-1.5 py-0.5 font-mono transition-colors hover:bg-[color:var(--surface-3)] hover:text-ink"
          title="Open the log folder"
        >
          v{version}
        </button>
      </div>
    </footer>
  )
}

function Divider(): React.ReactElement {
  return <span className="h-3 w-px bg-[color:var(--line)]" aria-hidden />
}

function Stat({
  label,
  value,
  tone
}: {
  label: string
  value: number
  tone?: 'ok' | 'bad'
}): React.ReactElement {
  const colour =
    tone === 'ok'
      ? 'text-[color:var(--color-ok)]'
      : tone === 'bad'
        ? 'text-[color:var(--color-bad)]'
        : 'text-ink-2'
  return (
    <span>
      <span className={`font-mono tabular-nums ${colour}`}>{value}</span>{' '}
      <span>{label}</span>
    </span>
  )
}

/**
 * Sticky completion notice. Windows toasts can be hidden by Focus Assist or
 * Action Center settings; this stays in the app until the user clears it.
 */
export function CompletionBanner({
  notice,
  onDismiss
}: {
  notice: CompletionNotice
  onDismiss: () => void
}): React.ReactElement {
  return (
    <div
      role="status"
      aria-live="assertive"
      data-status={notice.kind === 'error' ? 'failed' : 'completed'}
      className="mx-3 mb-2 flex shrink-0 items-center gap-2.5 rounded-lg border border-[color:var(--line-strong)] bg-[color:var(--surface-3)] px-3 py-2 shadow-lg"
    >
      <span className="shrink-0 text-[color:var(--tone-fg)]">
        {notice.kind === 'error' ? <IconAlert size={15} /> : <IconCheck size={15} />}
      </span>
      <span className="min-w-0 flex-1">
        <span className="block text-[11.5px] font-semibold uppercase tracking-wider text-ink">
          {notice.title}
        </span>
        <span className="block truncate text-xs text-ink-2" title={notice.message}>
          {notice.message}
        </span>
      </span>
      <button
        type="button"
        onClick={onDismiss}
        aria-label="Dismiss completion notice"
        title="Dismiss"
        className="shrink-0 rounded p-1 text-muted transition-colors hover:bg-[color:var(--surface-2)] hover:text-ink"
      >
        <IconClose size={13} />
      </button>
    </div>
  )
}

export function Toasts({
  toasts,
  onDismiss
}: {
  toasts: Toast[]
  onDismiss: (id: number) => void
}): React.ReactElement {
  if (toasts.length === 0) return <></>

  // Docked above the status bar rather than floated over the list: a recovery
  // notice arrives on every restart with active transfers and used to cover
  // the error text on the last row.
  return (
    <div className="shrink-0 border-t border-line bg-[color:var(--surface-2)] px-3 py-1.5" aria-live="polite">
      <div className="flex flex-wrap items-center gap-1.5">
        {toasts.map((toast) => (
          <button
            key={toast.id}
            type="button"
            onClick={() => onDismiss(toast.id)}
            title="Dismiss notification"
            className="animate-slide-down flex max-w-full items-center gap-1.5 rounded-md border border-line bg-[color:var(--surface-3)] py-1 pl-2 pr-1.5 text-left transition-colors hover:border-[color:var(--line-strong)]"
            data-status={toast.kind === 'error' ? 'failed' : toast.kind === 'success' ? 'completed' : undefined}
          >
            <span className="shrink-0 text-[color:var(--tone-fg)]">
              {toast.kind === 'error' ? (
                <IconAlert size={12} />
              ) : toast.kind === 'success' ? (
                <IconCheck size={12} />
              ) : (
                <IconClock size={12} />
              )}
            </span>
            <span className="selectable min-w-0 truncate text-[11.5px] text-ink-2">{toast.message}</span>
            <IconClose size={11} className="shrink-0 text-muted" />
          </button>
        ))}
      </div>
    </div>
  )
}
