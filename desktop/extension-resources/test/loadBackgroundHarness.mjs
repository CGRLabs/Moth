/**
 * Loads the real background script in a vm context with a fake chrome API.
 * Tests exercise the shipped code, not a reimplementation of it.
 */
import { readFileSync } from 'node:fs'
import vm from 'node:vm'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const testDirectory = dirname(fileURLToPath(import.meta.url))
const extensionRoot = join(testDirectory, '..')

export function loadBackgroundHarness(browser, { config = {}, fetcher, cookies = [] } = {}) {
  const extensionDirectory = join(extensionRoot, browser)
  const listeners = new Map()
  const calls = []
  const session = new Map()
  const downloads = new Map()
  const addListener = (name) => ({
    addListener(listener) {
      listeners.set(name, listener)
    }
  })
  const chrome = {
    action: {
      async setBadgeText() {},
      async setBadgeBackgroundColor() {}
    },
    alarms: {
      onAlarm: addListener('alarm'),
      create() {}
    },
    contextMenus: {
      onClicked: addListener('context-menu'),
      create() {}
    },
    cookies: {
      async getAll() {
        return cookies
      }
    },
    downloads: {
      onCreated: addListener('download'),
      onChanged: addListener('download-changed'),
      async cancel(id) {
        calls.push({ type: 'cancel', id })
      },
      async search({ id }) {
        const item = downloads.get(id)
        return item ? [item] : []
      }
    },
    notifications: { create() {} },
    runtime: {
      onInstalled: addListener('installed'),
      onStartup: addListener('startup'),
      onMessage: addListener('message'),
      async sendMessage() {},
      getURL(path) {
        return `chrome-extension://test/${path}`
      }
    },
    storage: {
      session: {
        async get(defaults) {
          const result = { ...defaults }
          for (const key of Object.keys(defaults)) {
            if (session.has(key)) result[key] = session.get(key)
          }
          return result
        },
        async set(values) {
          for (const [key, value] of Object.entries(values)) session.set(key, value)
        },
        async remove(key) {
          session.delete(key)
        }
      },
      local: {
        async get(defaults) {
          return { ...defaults, ...config }
        },
        async set() {}
      }
    },
    tabs: {
      async query() {
        return []
      },
      async create(options) {
        calls.push({ type: 'tab-create', options })
        return { id: 99, url: options?.url }
      },
      async remove(id) {
        calls.push({ type: 'tab-remove', id })
      },
      async update(id, options) {
        calls.push({ type: 'tab-update', id, options })
      },
      async sendMessage() {}
    }
  }
  const context = vm.createContext({
    AbortController,
    URL,
    chrome,
    console: { warn() {}, error() {}, log() {} },
    navigator: { userAgent: 'MothTest/1.0' },
    setTimeout: (callback) => setTimeout(callback, 0),
    fetch: async (...args) => {
      calls.push({ type: 'fetch', args })
      if (fetcher) return fetcher(...args)
      return { ok: true, status: 200, async json() { return { ok: true } } }
    },
    importScripts(...filenames) {
      for (const filename of filenames) {
        const path = join(extensionDirectory, filename)
        vm.runInContext(readFileSync(path, 'utf8'), context, { filename: path })
      }
    }
  })

  if (browser === 'firefox') {
    for (const filename of ['connectionDiagnostics.js', 'transferPolicy.js', 'indirect.js']) {
      const path = join(extensionDirectory, filename)
      vm.runInContext(readFileSync(path, 'utf8'), context, { filename: path })
    }
  }
  const backgroundFilename = browser === 'chrome' ? 'service-worker.js' : 'background.js'
  const backgroundPath = join(extensionDirectory, backgroundFilename)
  vm.runInContext(readFileSync(backgroundPath, 'utf8'), context, { filename: backgroundPath })

  return {
    calls,
    async createDownload(item) {
      downloads.set(item.id, item)
      await listeners.get('download')(item)
    },
    async changeDownload(delta) {
      await listeners.get('download-changed')(delta)
    },
    async clickContextMenu(info, tab) {
      await listeners.get('context-menu')(info, tab)
    },
    async alarm(name) {
      await listeners.get('alarm')({ name })
    }
  }
}
