/**
 * Compact live status for the plan currently shaping the queue.
 *
 * The plans page explains the details; this banner answers "why are these
 * downloads going first?" while the user is looking at the download list.
 */

import type { QueuePlan } from '@shared/types.js'
import { IconClock, IconClose, IconGauge } from './Icons.js'

interface Props {
  plans: QueuePlan[]
  onCancel: (id: string) => void
}

function remaining(ms: number): string {
  if (ms <= 0) return 'ending now'
  const minutes = Math.ceil(ms / 60_000)
  if (minutes < 60) return `${minutes} min left`
  const hours = Math.floor(minutes / 60)
  const rest = minutes % 60
  return rest === 0 ? `${hours}h left` : `${hours}h ${rest}m left`
}

export function PlanStatusBanner({ plans, onCancel }: Props): React.ReactElement | null {
  const active = plans.find((plan) => plan.status === 'running')
  const upcoming = plans
    .filter((plan) => plan.status === 'scheduled')
    .sort((a, b) => a.startsAt - b.startsAt)[0]
  const plan = active ?? upcoming
  if (!plan) return null

  const end = plan.startsAt + plan.durationMinutes * 60_000
  const detail = active
    ? `${plan.downloadIds.length} selected · ${remaining(end - Date.now())}`
    : `starts ${new Date(plan.startsAt).toLocaleString()}`

  return (
    <div
      role="status"
      className="flex shrink-0 items-center gap-2 border-b border-line bg-[color:var(--surface-2)] px-4 py-1.5"
      data-status={plan.mode === 'focus' ? 'active' : undefined}
    >
      <span className="shrink-0 text-[color:var(--color-info)]">
        {plan.mode === 'focus' ? <IconGauge size={13} /> : <IconClock size={13} />}
      </span>
      <span className="min-w-0 flex-1 truncate text-[11px] text-ink-2">
        <span className="font-semibold text-ink">{active ? 'Plan active' : 'Next plan'}</span>
        {' · '}
        {plan.mode === 'focus' ? 'Focus session' : 'Run window'}
        {' — '}
        <span className="truncate">{plan.name}</span>
        {' · '}
        <span className="font-mono tabular-nums">{detail}</span>
      </span>
      {active && plan.mode === 'focus' ? (
        <span className="hidden shrink-0 text-[10px] text-muted sm:inline">Other queued work is waiting</span>
      ) : null}
      <button
        type="button"
        onClick={() => onCancel(plan.id)}
        title="Cancel this plan"
        aria-label={`Cancel plan ${plan.name}`}
        className="shrink-0 rounded p-1 text-muted transition-colors hover:bg-[color:var(--surface-3)] hover:text-ink"
      >
        <IconClose size={12} />
      </button>
    </div>
  )
}
