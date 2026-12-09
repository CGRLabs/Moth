/**
 * Renderer diagnostics.
 *
 * Imported before the rest of the app so an import-time crash is reported too.
 * Inside Tauri the failure is forwarded to the Rust process, which prints it to
 * the terminal running `tauri dev`; in a plain browser it only reaches the
 * console. Without this, a React crash is just a white window.
 */

interface DiagnosticPayload {
  kind: 'uncaught-error' | 'unhandled-rejection'
  message: string
  stack?: string
}

interface TauriInternals {
  invoke: (command: string, args: unknown) => Promise<unknown>
}

function report(payload: DiagnosticPayload): void {
  console.error('[moth] renderer diagnostic', payload)
  const internals = (window as unknown as { __TAURI_INTERNALS__?: TauriInternals })
    .__TAURI_INTERNALS__
  if (!internals) return
  void internals
    .invoke('moth_dispatch', { method: 'moth:diagnostic:renderer-error', args: payload })
    .catch(() => {})
}

window.addEventListener('error', (event) => {
  report({
    kind: 'uncaught-error',
    message: String(event.message),
    ...(event.error instanceof Error && event.error.stack ? { stack: event.error.stack } : {})
  })
})

window.addEventListener('unhandledrejection', (event) => {
  const reason: unknown = event.reason
  report({
    kind: 'unhandled-rejection',
    message: reason instanceof Error ? reason.message : String(reason),
    ...(reason instanceof Error && reason.stack ? { stack: reason.stack } : {})
  })
})
