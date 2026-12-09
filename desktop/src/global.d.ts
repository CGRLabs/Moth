import type { MothApi } from './bridge.js'

declare global {
  interface Window {
    /** Installed by ./bridge.ts; the renderer's only native capability. */
    moth: MothApi
  }
}

export {}
