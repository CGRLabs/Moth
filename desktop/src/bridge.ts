/**
 * Tauri bridge.
 *
 * Replaces the Electron preload (`src/preload/index.ts` in the original app)
 * with the same renderer-facing contract:
 *
 *   window.moth.invoke.<method>(payload) -> Promise<result>
 *   window.moth.on.<event>(listener)      -> unsubscribe function
 *
 * Every invoke call goes through one generic Rust command, `moth_dispatch`,
 * with the original IPC channel name as `method`. Events are Tauri events
 * named with the original IPC channel strings (`moth:event:*`), so the
 * renderer copied from the TypeScript app needs no changes.
 */

import { invoke as tauriInvoke } from '@tauri-apps/api/core'
import { listen } from '@tauri-apps/api/event'
import {
  IpcChannel,
  IpcEvent,
  type IpcEventMap,
  type IpcInvokeMap
} from '@shared/ipc.js'

export interface RendererDiagnostic {
  kind: 'uncaught-error' | 'unhandled-rejection'
  message: string
  stack?: string
  source?: string
  line?: number
  column?: number
}

type Invoke<C extends keyof IpcInvokeMap> = (
  payload?: IpcInvokeMap[C]['req'] extends void ? undefined : IpcInvokeMap[C]['req']
) => Promise<IpcInvokeMap[C]['res']>

type Subscribe<C extends keyof IpcEventMap> = (
  listener: (payload: IpcEventMap[C]) => void
) => () => void

/**
 * Channel keys whose preload method name is not a plain lower-first camelCase
 * of the channel key (the Hugging Face family). Kept in sync with
 * `src/preload/index.ts` of the TypeScript app.
 */
const INVOKE_KEY_OVERRIDES = {
  HuggingFaceInspect: 'inspectHuggingFace',
  HuggingFaceDownload: 'downloadHuggingFace',
  HuggingFaceStatus: 'getHuggingFaceStatus',
  HuggingFaceConnect: 'connectHuggingFace',
  HuggingFaceDisconnect: 'disconnectHuggingFace',
  HuggingFaceCheckAccess: 'checkHuggingFaceAccess',
  HuggingFaceOpenTokenPage: 'openHuggingFaceTokenPage',
  HuggingFaceOpenRepo: 'openHuggingFaceRepo'
} as const

type InvokeKey<K extends keyof typeof IpcChannel> = K extends keyof typeof INVOKE_KEY_OVERRIDES
  ? (typeof INVOKE_KEY_OVERRIDES)[K]
  : CamelCase<K & string>

export type InvokeApi = {
  [K in keyof typeof IpcChannel as InvokeKey<K>]: Invoke<(typeof IpcChannel)[K] & keyof IpcInvokeMap>
}

export type SubscribeApi = {
  [K in keyof typeof IpcEvent as CamelCase<K>]: Subscribe<(typeof IpcEvent)[K] & keyof IpcEventMap>
}

/** `GetAppInfo` -> `getAppInfo`; the preload contract is camelCase. */
type CamelCase<S extends string> = S extends `${infer First}${infer Rest}`
  ? `${Lowercase<First>}${Rest}`
  : S

function camelCase(key: string): string {
  return key.charAt(0).toLowerCase() + key.slice(1)
}

function invokeMethodName(key: string): string {
  return (
    INVOKE_KEY_OVERRIDES[key as keyof typeof INVOKE_KEY_OVERRIDES] ?? camelCase(key)
  )
}

export interface MothApi {
  invoke: InvokeApi
  on: SubscribeApi
  reportDiagnostic: (diagnostic: RendererDiagnostic) => void
  platform: string
}

function buildInvoke<C extends keyof IpcInvokeMap>(channel: C): Invoke<C> {
  return ((payload?: unknown) =>
    tauriInvoke('moth_dispatch', {
      method: channel,
      args: payload ?? null
    })) as Invoke<C>
}

function buildSubscribe<C extends keyof IpcEventMap>(channel: C): Subscribe<C> {
  return (listener: (payload: IpcEventMap[C]) => void) => {
    let unlisten: (() => void) | null = null
    let disposed = false

    // `listen` is async; the contract the renderer relies on is synchronous
    // unsubscribe, so a cleanup that races registration stops it afterwards.
    void listen<IpcEventMap[C]>(channel, (event) => listener(event.payload)).then((stop) => {
      if (disposed) stop()
      else unlisten = stop
    })

    return () => {
      disposed = true
      unlisten?.()
      unlisten = null
    }
  }
}

const invoke = Object.fromEntries(
  Object.entries(IpcChannel).map(([method, channel]) => [
    invokeMethodName(method),
    buildInvoke(channel as keyof IpcInvokeMap)
  ])
) as InvokeApi

const on = Object.fromEntries(
  Object.entries(IpcEvent).map(([method, channel]) => [
    camelCase(method),
    buildSubscribe(channel as keyof IpcEventMap)
  ])
) as SubscribeApi

function detectPlatform(): string {
  const agent = navigator.userAgent
  if (agent.includes('Windows')) return 'win32'
  if (agent.includes('Mac')) return 'darwin'
  return 'linux'
}

const moth: MothApi = {
  invoke,
  on,
  reportDiagnostic: (diagnostic) => {
    // No Electron main process to report to; keep the diagnostic visible.
    console.error('[moth] renderer diagnostic', diagnostic)
  },
  platform: detectPlatform()
}

// In a plain browser (`npm run dev` without Tauri) the Tauri IPC does not
// exist; leave window.moth unset so moth-browser-stub can install its
// read-only fixture for visual work.
const inTauri = '__TAURI_INTERNALS__' in (window as unknown as Record<string, unknown>)

if (inTauri && !window.moth) {
  window.moth = moth
}
