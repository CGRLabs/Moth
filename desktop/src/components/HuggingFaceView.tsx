/**
 * Hugging Face browser.
 *
 * Metadata-only view: this screen never downloads bytes. Selection is kept in
 * the renderer and handed to the engine as a batch when the user commits.
 */

import { useEffect, useMemo, useState } from 'react'
import type {
  HuggingFaceAuthStatus,
  HuggingFaceFile,
  HuggingFaceInspection,
  HuggingFacePreset
} from '@shared/huggingFace.js'
import { huggingFaceRepoUrl, matchesHuggingFacePreset } from '@shared/huggingFace.js'
import { formatBytes } from '../lib/format.js'
import {
  IconCheck,
  IconClock,
  IconExternal,
  IconFolder,
  IconGauge,
  IconHuggingFace,
  IconRefresh,
  IconShield
} from './Icons.js'

interface Props {
  notify: (kind: 'success' | 'error' | 'info', message: string) => void
}

type TypeFilter = 'all' | string
type SizeFilter = 'all' | 'small' | 'medium' | 'large'

const PRESETS: Array<{ id: HuggingFacePreset; label: string }> = [
  { id: 'all', label: 'All files' },
  { id: 'weights', label: 'Weights' },
  { id: 'configs', label: 'Configs' },
  { id: 'data', label: 'Data' },
  { id: 'small', label: 'Under 100 MB' }
]

const SIZES: Array<{ id: SizeFilter; label: string }> = [
  { id: 'all', label: 'Any size' },
  { id: 'small', label: '< 100 MB' },
  { id: 'medium', label: '100 MB – 1 GB' },
  { id: 'large', label: '> 1 GB' }
]

function sizeMatches(file: HuggingFaceFile, filter: SizeFilter): boolean {
  if (filter === 'all') return true
  if (filter === 'small') return file.size < 100 * 1024 * 1024
  if (filter === 'medium') return file.size >= 100 * 1024 * 1024 && file.size <= 1024 * 1024 * 1024
  return file.size > 1024 * 1024 * 1024
}

export function HuggingFaceView({ notify }: Props): React.ReactElement {
  const [url, setUrl] = useState('')
  const [inspection, setInspection] = useState<HuggingFaceInspection | null>(null)
  const [loading, setLoading] = useState(false)
  const [selected, setSelected] = useState<Set<string>>(new Set())
  const [preset, setPreset] = useState<HuggingFacePreset>('all')
  const [type, setType] = useState<TypeFilter>('all')
  const [size, setSize] = useState<SizeFilter>('all')
  const [query, setQuery] = useState('')
  const [useFocus, setUseFocus] = useState(false)
  const [auth, setAuth] = useState<HuggingFaceAuthStatus | null>(null)
  const [token, setToken] = useState('')
  const [connecting, setConnecting] = useState(false)
  const [accessMessage, setAccessMessage] = useState<string | null>(null)

  useEffect(() => {
    void window.moth.invoke.getHuggingFaceStatus().then(setAuth).catch(() => setAuth(null))
  }, [])

  const types = useMemo(() => {
    const found = new Set((inspection?.files ?? []).map((file) => file.extension).filter(Boolean))
    return [...found].sort().slice(0, 20)
  }, [inspection])

  const visible = useMemo(() => {
    const needle = query.trim().toLowerCase()
    return (inspection?.files ?? []).filter((file) =>
      matchesHuggingFacePreset(preset, file) &&
      (type === 'all' || file.extension === type) &&
      sizeMatches(file, size) &&
      (!needle || file.path.toLowerCase().includes(needle))
    )
  }, [inspection, preset, type, size, query])

  const selectedFiles = useMemo(
    () => (inspection?.files ?? []).filter((file) => selected.has(file.path)),
    [inspection, selected]
  )
  const selectedBytes = selectedFiles.reduce((sum, file) => sum + file.size, 0)
  const detail = selectedFiles[0] ?? visible[0] ?? null

  const inspect = async (target: string): Promise<void> => {
    if (!target.trim()) return
    setLoading(true)
    try {
      const result = await window.moth.invoke.inspectHuggingFace({ url: target.trim() })
      setInspection(result)
      setUrl(target.trim())
      setSelected(new Set())
      setAccessMessage(null)
    } catch (error) {
      notify('error', `Could not inspect repository: ${messageOf(error)}`)
    } finally {
      setLoading(false)
    }
  }

  const openFolder = async (path: string): Promise<void> => {
    if (!inspection) return
    await inspect(huggingFaceRepoUrl({ ...inspection.ref, treePath: path }))
  }

  const connect = async (): Promise<void> => {
    if (!token.trim()) return
    setConnecting(true)
    try {
      const next = await window.moth.invoke.connectHuggingFace({ token: token.trim() })
      setAuth(next)
      setToken('')
      notify('success', `Connected as ${next.username ?? 'Hugging Face account'}.`)
      if (inspection) await inspect(huggingFaceRepoUrl(inspection.ref))
    } catch (error) {
      notify('error', `Could not connect: ${messageOf(error)}`)
    } finally {
      setConnecting(false)
    }
  }

  const disconnect = async (): Promise<void> => {
    try {
      setAuth(await window.moth.invoke.disconnectHuggingFace())
      setAccessMessage(null)
      notify('info', 'Hugging Face account disconnected.')
    } catch (error) {
      notify('error', `Could not disconnect: ${messageOf(error)}`)
    }
  }

  const checkAccess = async (): Promise<void> => {
    if (!inspection) return
    try {
      const result = await window.moth.invoke.checkHuggingFaceAccess({ url: huggingFaceRepoUrl(inspection.ref) })
      setAccessMessage(result.message)
      notify(result.allowed ? 'success' : 'error', result.message)
    } catch (error) {
      notify('error', `Could not check access: ${messageOf(error)}`)
    }
  }

  const markVisible = (checked: boolean): void => {
    setSelected((current) => {
      const next = new Set(current)
      for (const file of visible) {
        if (checked) next.add(file.path)
        else next.delete(file.path)
      }
      return next
    })
  }

  const toggle = (path: string): void => {
    setSelected((current) => {
      const next = new Set(current)
      if (next.has(path)) next.delete(path)
      else next.add(path)
      return next
    })
  }

  const download = async (): Promise<void> => {
    if (!inspection || selectedFiles.length === 0) return
    if (inspection.gated && !auth?.connected) {
      notify('error', 'Connect a Hugging Face account that has accepted this repository before downloading.')
      return
    }
    setLoading(true)
    try {
      const now = Date.now()
      const result = await window.moth.invoke.downloadHuggingFace({
        url: huggingFaceRepoUrl(inspection.ref),
        paths: selectedFiles.map((file) => file.path),
        ...(useFocus
          ? {
              plan: {
                name: 'Hugging Face focus',
                startsAt: now,
                durationMinutes: 480,
                mode: 'focus' as const,
                strategy: 'queue-order' as const,
                endAction: 'continue' as const
              }
            }
          : {})
      })
      notify(
        'success',
        `${result.downloads.length} file${result.downloads.length === 1 ? '' : 's'} added${result.plans.length > 0 ? ' with a focus session' : ''}.`
      )
      setSelected(new Set())
    } catch (error) {
      notify('error', `Could not add files: ${messageOf(error)}`)
    } finally {
      setLoading(false)
    }
  }

  return (
    <section className="mx-auto max-w-[1100px] px-5 py-6 sm:px-8">
      <section className="mb-4 overflow-hidden rounded-2xl border border-line bg-[color:var(--surface-2)]">
        <div className="flex flex-wrap items-start gap-4 p-5">
          <span className="grid size-12 shrink-0 place-items-center rounded-2xl bg-[color:var(--surface-3)] text-[color:var(--color-brand-500)]">
            <IconHuggingFace size={26} />
          </span>
          <div className="min-w-0 flex-1">
            <p className="text-[10px] font-semibold uppercase tracking-[0.14em] text-muted">Specialized source</p>
            <h1 className="mt-1 text-xl font-semibold text-ink">Hugging Face</h1>
            <p className="mt-1 max-w-2xl text-[12px] leading-relaxed text-muted">
              Browse models and datasets before you commit. Pick only the files you need, and let Moth
              handle the heavy, flaky part.
            </p>
            <div className="mt-3 flex flex-wrap gap-1.5">
              {['Chunk-verified', 'Resumable', 'LFS SHA-256', 'Staged .mothpart'].map((label) => (
                <span key={label} className="inline-flex items-center gap-1 rounded-full border border-line bg-[color:var(--surface)] px-2 py-1 text-[10.5px] text-ink-2">
                  <IconShield size={10} /> {label}
                </span>
              ))}
            </div>
          </div>
        </div>
        <div className="border-t border-line bg-[color:var(--surface)] px-5 py-2.5 text-[11px] leading-relaxed text-muted">
          A dropped connection does not cost you the file. Moth keeps verified chunks on disk, resumes from
          the last safe range, and only renames a file after the whole download verifies.
        </div>
      </section>

      <section className="mb-4 rounded-xl border border-line bg-[color:var(--surface-2)] p-4">
        <div className="flex flex-wrap items-center gap-2">
          <IconHuggingFace size={15} />
          <h2 className="text-[12px] font-semibold text-ink">Hugging Face account</h2>
          <span className={`rounded-full px-2 py-0.5 text-[10px] font-semibold ${auth?.connected ? 'bg-[color:var(--status-success-surface)] text-[color:var(--status-success)]' : 'bg-[color:var(--surface-3)] text-muted'}`}>
            {auth?.connected ? `Connected as ${auth.username ?? 'account'}` : 'Not connected'}
          </span>
          <button type="button" onClick={() => void window.moth.invoke.openHuggingFaceTokenPage()} className="ml-auto inline-flex items-center gap-1 rounded-md border border-line px-2 py-1 text-[10px] text-ink-2">
            <IconExternal size={11} /> Create token
          </button>
        </div>
        {auth?.connected ? (
          <div className="mt-2 flex flex-wrap items-center gap-2 text-[10px] text-muted">
            <span>Token type: {auth.tokenType ?? 'unknown'}</span>
            <span>·</span>
            <span>{auth.persisted ? 'Stored in the OS vault' : 'Session only'}</span>
            <button type="button" onClick={() => void disconnect()} className="ml-auto rounded-md border border-line px-2 py-1 text-[10px]">Disconnect</button>
          </div>
        ) : (
          <div className="mt-3 flex flex-wrap gap-2">
            <input
              type="password"
              value={token}
              onChange={(event) => setToken(event.target.value)}
              placeholder="hf_… read token"
              className="min-w-[220px] flex-1 rounded-md border border-line bg-[color:var(--surface)] px-2.5 py-2 text-[11px] text-ink"
            />
            <button type="button" onClick={() => void connect()} disabled={connecting || !token.trim()} className="rounded-md border border-line px-3 py-2 text-[10px] font-semibold text-ink disabled:opacity-50">
              {connecting ? 'Checking…' : 'Connect'}
            </button>
          </div>
        )}
        <p className="mt-2 text-[10px] leading-relaxed text-muted">
          Gated repositories still require you to accept their terms in a browser. The token only proves
          which account is asking; it never accepts terms for you.
        </p>
      </section>

      <form
        onSubmit={(event) => {
          event.preventDefault()
          void inspect(url)
        }}
        className="mb-4 flex gap-2"
      >
        <input
          value={url}
          onChange={(event) => setUrl(event.target.value)}
          placeholder="https://huggingface.co/datasets/owner/repo"
          className="min-w-0 flex-1 rounded-md border border-line bg-[color:var(--surface)] px-3 py-2 text-[12px] text-ink"
        />
        <button type="submit" disabled={loading || !url.trim()} className="btn-primary shrink-0 rounded-md px-4 py-2 text-[11px] font-semibold disabled:opacity-50">
          {loading ? 'Inspecting…' : 'Inspect'}
        </button>
      </form>

      {inspection ? (
        <>
          <div className="mb-4 flex flex-wrap items-start justify-between gap-3 rounded-xl border border-line bg-[color:var(--surface-2)] p-4">
            <div className="min-w-0">
              <p className="text-[10.5px] font-semibold uppercase tracking-wider text-muted">
                {inspection.ref.kind} · {inspection.ref.revision}
              </p>
              <h2 className="mt-1 text-[15px] font-semibold text-ink">{inspection.title}</h2>
              <p className="mt-1 text-[11px] text-muted">
                {inspection.files.length} files · {formatBytes(inspection.totalSize)}
                {inspection.ref.treePath ? ` · /${inspection.ref.treePath}` : ''}
              </p>
            </div>
            <div className="flex items-center gap-2">
              {inspection.gated ? (
                <span className="rounded-full bg-[color:var(--status-warning-surface)] px-2 py-1 text-[10px] font-semibold text-[color:var(--status-warning)]">
                  Gated
                </span>
              ) : null}
              {inspection.ref.treePath ? (
                <button type="button" onClick={() => void openFolder('')} className="rounded-md border border-line px-2 py-1 text-[10px]">
                  Root
                </button>
              ) : null}
              <button type="button" onClick={() => void inspect(url)} title="Refresh metadata" className="rounded-md border border-line p-1.5">
                <IconRefresh size={13} />
              </button>
            </div>
          </div>

          {inspection.gated ? (
            <div className="mb-4 rounded-lg border border-line bg-[color:var(--status-warning-surface)] px-3 py-2.5 text-[11px] text-[color:var(--status-warning)]">
              <p>{inspection.note ?? 'This repository is gated. Accept its terms in a browser first.'}</p>
              <div className="mt-2 flex flex-wrap gap-1.5">
                <button type="button" onClick={() => void window.moth.invoke.openHuggingFaceRepo({ url: huggingFaceRepoUrl(inspection.ref) })} className="inline-flex items-center gap-1 rounded-md border border-current px-2 py-1 text-[10px]">
                  <IconExternal size={11} /> Open repository
                </button>
                <button type="button" onClick={() => void checkAccess()} className="inline-flex items-center gap-1 rounded-md border border-current px-2 py-1 text-[10px]">
                  <IconCheck size={11} /> Recheck access
                </button>
              </div>
            </div>
          ) : inspection.note ? (
            <p className="mb-4 rounded-lg border border-line bg-[color:var(--status-info-surface)] px-3 py-2 text-[11px] text-[color:var(--status-info)]">
              {inspection.note}
            </p>
          ) : null}
          {accessMessage ? (
            <p className="mb-4 rounded-lg border border-line bg-[color:var(--surface-2)] px-3 py-2 text-[11px] text-ink-2">
              {accessMessage}
            </p>
          ) : null}

          {inspection.folders.length > 0 ? (
            <div className="mb-4">
              <p className="mb-2 text-[11px] font-semibold text-ink-2">Folders</p>
              <div className="flex flex-wrap gap-1.5">
                {inspection.folders.map((folder) => (
                  <button
                    key={folder.path}
                    type="button"
                    onClick={() => void openFolder(folder.path)}
                    className="inline-flex items-center gap-1.5 rounded-md border border-line px-2.5 py-1.5 text-[11px] text-ink-2 hover:bg-[color:var(--surface-2)]"
                  >
                    <IconFolder size={12} /> {folder.name}
                  </button>
                ))}
              </div>
            </div>
          ) : null}

          <div className="mb-3 flex flex-wrap items-center gap-1.5">
            {PRESETS.map((item) => (
              <button
                key={item.id}
                type="button"
                aria-pressed={preset === item.id}
                onClick={() => setPreset(item.id)}
                className={`rounded-md border px-2.5 py-1.5 text-[10px] ${preset === item.id ? 'border-[color:var(--color-brand-500)] bg-[color:var(--surface-3)] text-ink' : 'border-line text-muted hover:text-ink'}`}
              >
                {item.label}
              </button>
            ))}
            <select value={type} onChange={(event) => setType(event.target.value)} className="rounded-md border border-line bg-[color:var(--surface)] px-2 py-1.5 text-[10px]">
              <option value="all">All types</option>
              {types.map((value) => <option key={value} value={value}>{value}</option>)}
            </select>
            <select value={size} onChange={(event) => setSize(event.target.value as SizeFilter)} className="rounded-md border border-line bg-[color:var(--surface)] px-2 py-1.5 text-[10px]">
              {SIZES.map((item) => <option key={item.id} value={item.id}>{item.label}</option>)}
            </select>
            <input value={query} onChange={(event) => setQuery(event.target.value)} placeholder="Filter path" className="min-w-[120px] flex-1 rounded-md border border-line bg-[color:var(--surface)] px-2 py-1.5 text-[10px]" />
            <button type="button" onClick={() => markVisible(true)} className="rounded-md border border-line px-2 py-1.5 text-[10px]">Mark all</button>
            <button type="button" onClick={() => markVisible(false)} className="rounded-md border border-line px-2 py-1.5 text-[10px]">Unmark all</button>
          </div>

          <div className="grid gap-4 lg:grid-cols-[minmax(0,1fr)_260px]">
            <div className="max-h-[520px] overflow-y-auto rounded-xl border border-line">
              {visible.length === 0 ? (
                <p className="px-4 py-8 text-center text-[11px] text-muted">No files match these filters.</p>
              ) : visible.map((file) => (
                <label key={file.path} className="flex items-center gap-2.5 border-b border-line px-3 py-2 text-[11px] last:border-b-0 hover:bg-[color:var(--surface-2)]">
                  <input type="checkbox" checked={selected.has(file.path)} onChange={() => toggle(file.path)} />
                  <span className="min-w-0 flex-1 truncate" title={file.path}>{file.name}</span>
                  {file.quantization ? <span className="shrink-0 rounded bg-[color:var(--surface-3)] px-1.5 py-0.5 text-[10px]">{file.quantization}</span> : null}
                  {file.shard ? <span className="shrink-0 rounded bg-[color:var(--surface-3)] px-1.5 py-0.5 text-[10px]">{file.shard.index}/{file.shard.total}</span> : null}
                  <span className="shrink-0 text-[10.5px] text-muted">{file.storage}</span>
                  <span className="shrink-0 font-mono tabular-nums text-[10.5px]">{formatBytes(file.size)}</span>
                </label>
              ))}
            </div>

            <aside className="rounded-xl border border-line bg-[color:var(--surface-2)] p-4">
              <p className="text-[10px] font-semibold uppercase tracking-wider text-muted">Ready record</p>
              {detail ? (
                <>
                  <h3 className="mt-2 break-words text-[12px] font-semibold text-ink" title={detail.path}>{detail.name}</h3>
                  <Record label="Path" value={detail.path} />
                  <Record label="Size" value={formatBytes(detail.size)} />
                  <Record label="Type" value={detail.extension || 'file'} />
                  <Record label="Storage" value={detail.storage} />
                  <Record label="Scan" value="Provider metadata" />
                  <Record label="State" value="Ready" />
                  {detail.lfsOid ? <Record label="SHA-256" value={`${detail.lfsOid.slice(0, 12)}…`} /> : null}
                  {detail.quantization ? <Record label="Quantization" value={`${detail.quantization} (inferred)`} /> : null}
                </>
              ) : (
                <p className="mt-2 text-[11px] text-muted">Select or hover a file to see its record.</p>
              )}
              <div className="mt-4 border-t border-line pt-3">
                <div className="flex justify-between text-[11px]"><span className="text-muted">Selected</span><span className="font-mono">{selectedFiles.length}</span></div>
                <div className="flex justify-between text-[11px]"><span className="text-muted">Total</span><span className="font-mono">{formatBytes(selectedBytes)}</span></div>
                <label className="mt-3 flex items-center gap-2 text-[10px] text-muted">
                  <input type="checkbox" checked={useFocus} onChange={(event) => setUseFocus(event.target.checked)} />
                  <IconGauge size={12} /> Focus these for 8 hours
                </label>
                <button type="button" onClick={() => void download()} disabled={loading || selectedFiles.length === 0} className="btn-primary mt-3 w-full rounded-md px-3 py-2 text-[11px] font-semibold disabled:opacity-50">
                  {useFocus ? 'Add and focus' : 'Download selected'}
                </button>
                <p className="mt-2 flex items-center gap-1 text-[10.5px] text-muted"><IconClock size={11} /> Files go to review before bytes move.</p>
              </div>
            </aside>
          </div>
        </>
      ) : (
        <div className="rounded-xl border border-dashed border-line px-4 py-12 text-center">
          <IconFolder size={20} className="mx-auto text-muted" />
          <p className="mt-3 text-[12px] text-ink-2">Paste a Hugging Face model or dataset URL to inspect it.</p>
          <p className="mt-1 text-[11px] text-muted">Nothing is downloaded until you mark files and confirm.</p>
        </div>
      )}
    </section>
  )
}

function Record({ label, value }: { label: string; value: string }): React.ReactElement {
  return (
    <div className="mt-2 flex justify-between gap-3 text-[10px]">
      <span className="shrink-0 text-muted">{label}</span>
      <span className="min-w-0 truncate text-right text-ink-2" title={value}>{value}</span>
    </div>
  )
}

function messageOf(error: unknown): string {
  if (error && typeof error === 'object' && 'message' in error) return String(error.message)
  return String(error)
}
