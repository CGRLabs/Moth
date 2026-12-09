/**
 * Coalesced terminal-event counts and the message shown to the user.
 *
 * Shared by the main-process desktop toast and the renderer's sticky banner so
 * both channels describe the same completion in the same words.
 */

export interface TerminalCounts {
  completed: number
  failed: number
  firstCompleted: string
  firstFailure: string
}

export function emptyTerminalCounts(): TerminalCounts {
  return { completed: 0, failed: 0, firstCompleted: '', firstFailure: '' }
}

export interface CompletionNoticeContent {
  kind: 'success' | 'error'
  title: string
  message: string
}

/** Turns a batch of terminal events into a single human-readable notice. */
export function describeTerminalCounts(counts: TerminalCounts): CompletionNoticeContent {
  const { completed, failed, firstCompleted, firstFailure } = counts

  if (completed === 1 && failed === 0) {
    return {
      kind: 'success',
      title: 'Download complete',
      message: `${firstCompleted || 'A download'} finished downloading`
    }
  }
  if (completed === 0 && failed === 1) {
    return {
      kind: 'error',
      title: 'Download failed',
      message: firstFailure || 'A download failed. Check Moth for details.'
    }
  }
  if (completed === 0) {
    return {
      kind: 'error',
      title: 'Downloads failed',
      message: `${failed} downloads failed. Check Moth for details.`
    }
  }
  if (failed === 0) {
    return {
      kind: 'success',
      title: 'Downloads complete',
      message: `${completed} downloads finished`
    }
  }
  return {
    kind: 'error',
    title: 'Downloads finished',
    message: `${completed} completed, ${failed} failed. Check Moth for details.`
  }
}
