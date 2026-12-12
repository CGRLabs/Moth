/**
 * Runtime handoff tests through the real background script: cancelling only
 * after acceptance, HTML downloads left alone, and cookie/user-agent forwarding.
 */
import { describe, it } from 'node:test'
import assert from 'node:assert/strict'
import { loadBackgroundHarness } from './loadBackgroundHarness.mjs'

const tick = () => new Promise((resolve) => setTimeout(resolve, 25))

for (const browser of ['chrome', 'firefox']) {
  describe(`background download handoff (${browser})`, () => {
    it('cancels only after the app accepts the download', async () => {
      const harness = loadBackgroundHarness(browser, {
        config: { autoIntercept: true, port: 24678, token: 'test-token' }
      })
      await harness.createDownload({
        id: 12,
        url: 'https://files.example/clip.mp4',
        filename: 'C:\\Downloads\\clip.mp4',
        referrer: 'https://files.example/watch'
      })

      assert.deepEqual(harness.calls.map((call) => call.type), ['fetch', 'cancel'])
      assert.equal(harness.calls[1].id, 12)
      assert.ok(harness.calls[0].args[0].endsWith('/ingest'))
    })

    it('keeps excluded files in the browser without sending them', async () => {
      const harness = loadBackgroundHarness(browser, {
        config: { autoIntercept: true, excludedTypes: 'mp4' }
      })
      await harness.createDownload({
        id: 13,
        url: 'https://files.example/clip.mp4',
        filename: 'clip.mp4'
      })

      assert.deepEqual(harness.calls, [])
    })

    it('leaves the browser download running when the app rejects the handoff', async () => {
      const harness = loadBackgroundHarness(browser, {
        config: { autoIntercept: true, port: 24678, token: 'test-token' },
        fetcher: async () => ({
          ok: false,
          status: 503,
          async json() {
            return { error: 'unavailable' }
          }
        })
      })
      await harness.createDownload({
        id: 14,
        url: 'https://files.example/clip.mp4',
        filename: 'clip.mp4'
      })

      assert.deepEqual(harness.calls.map((call) => call.type), ['fetch'])
    })

    it('sends an extension-less download link without a guessed filename', async () => {
      const harness = loadBackgroundHarness(browser, {
        config: { autoIntercept: true, port: 24678, token: 'test-token' }
      })
      await harness.createDownload({
        id: 15,
        url: 'https://files.example/download/pc/',
        filename: 'pc'
      })

      const body = JSON.parse(harness.calls[0]?.args[1]?.body ?? '{}')
      assert.equal(body.url, 'https://files.example/download/pc/')
      assert.equal(body.filename, undefined)
      assert.deepEqual(harness.calls.map((call) => call.type), ['fetch', 'cancel'])
    })

    it('keeps a real filename when the URL names a file', async () => {
      const harness = loadBackgroundHarness(browser, {
        config: { autoIntercept: true, port: 24678, token: 'test-token' }
      })
      await harness.createDownload({
        id: 16,
        url: 'https://files.example/download/pc',
        filename: 'setup.exe'
      })

      const body = JSON.parse(harness.calls[0]?.args[1]?.body ?? '{}')
      assert.equal(body.filename, 'setup.exe')
    })

    it('forwards the final URL, cookies and user agent', async () => {
      const harness = loadBackgroundHarness(browser, {
        config: { autoIntercept: true, port: 24678, token: 'test-token' },
        cookies: [
          { name: 'sid', value: 'abc' },
          { name: 'theme', value: 'dark' }
        ]
      })
      await harness.createDownload({
        id: 17,
        url: 'https://files.example/start',
        finalUrl: 'https://cdn.example/real.bin',
        filename: 'real.bin',
        referrer: 'https://files.example/page'
      })

      const body = JSON.parse(harness.calls[0]?.args[1]?.body ?? '{}')
      assert.equal(body.url, 'https://cdn.example/real.bin')
      assert.equal(body.cookies, 'sid=abc; theme=dark')
      assert.equal(body.userAgent, 'MothTest/1.0')
      assert.equal(body.referer, 'https://files.example/page')
    })

    it('never hands an HTML download to Moth', async () => {
      const harness = loadBackgroundHarness(browser, {
        config: { autoIntercept: true, port: 24678, token: 'test-token' }
      })
      await harness.createDownload({
        id: 18,
        url: 'https://files.example/landing',
        filename: 'landing.html',
        mime: 'text/html'
      })

      assert.deepEqual(harness.calls, [])
    })

    it('cold-starts Moth for an explicit context-menu send without a saved pairing token', async () => {
      const harness = loadBackgroundHarness(browser, {
        config: { port: 24678, token: '' },
        fetcher: async () => {
          throw new Error('connection refused')
        }
      })
      await harness.clickContextMenu(
        { menuItemId: 'moth-download', linkUrl: 'https://files.example/clip.mp4' },
        { id: 7, url: 'https://files.example/page' }
      )

      assert.equal(harness.calls.at(-1)?.type, 'tab-update')
      assert.equal(
        harness.calls.at(-1)?.options.url,
        `moth://download?url=${encodeURIComponent('https://files.example/clip.mp4')}`
      )
    })

    it('captures the download a link starts in a background tab', async () => {
      const harness = loadBackgroundHarness(browser, {
        config: { port: 24678, token: 'test-token' },
        cookies: [{ name: 'sid', value: 'abc' }],
        fetcher: async (url, init) => {
          if (init?.method === 'POST') {
            return { ok: true, status: 200, async json() { return { ok: true } } }
          }
          // The link itself is an HTML landing page, not the file.
          return {
            ok: true,
            status: 200,
            url,
            headers: { get: () => 'text/html; charset=utf-8' },
            body: { async cancel() {} }
          }
        }
      })
      await harness.clickContextMenu(
        { menuItemId: 'moth-download-link', linkUrl: 'https://files.example/page', pageUrl: 'https://files.example/' },
        { id: 7, url: 'https://files.example/' }
      )
      assert.ok(harness.calls.some((call) => call.type === 'tab-create'))

      await harness.createDownload({
        id: 21,
        url: 'https://cdn.example/generated.bin',
        filename: 'generated.bin',
        referrer: 'https://files.example/page'
      })
      await tick()

      const post = harness.calls.find((call) => call.type === 'fetch' && call.args[1]?.method === 'POST')
      assert.ok(post, 'the captured download was forwarded')
      const body = JSON.parse(post.args[1].body)
      assert.equal(body.url, 'https://cdn.example/generated.bin')
      assert.equal(body.cookies, 'sid=abc')
      assert.ok(harness.calls.some((call) => call.type === 'cancel' && call.id === 21))
      assert.ok(harness.calls.some((call) => call.type === 'tab-remove' && call.id === 99))
    })

    it('does not send a page capture that turns out to be HTML', async () => {
      const harness = loadBackgroundHarness(browser, {
        config: { port: 24678, token: 'test-token' },
        fetcher: async (url, init) => {
          if (init?.method === 'POST') return { ok: true, status: 200, async json() { return { ok: true } } }
          return {
            ok: true,
            status: 200,
            url,
            headers: { get: () => 'text/html' },
            body: { async cancel() {} }
          }
        }
      })
      await harness.clickContextMenu(
        { menuItemId: 'moth-download-link', linkUrl: 'https://files.example/page' },
        { id: 7, url: 'https://files.example/' }
      )
      await harness.createDownload({
        id: 22,
        url: 'https://cdn.example/landing.html',
        filename: 'landing.html',
        mime: 'text/html'
      })
      await tick()

      assert.equal(
        harness.calls.filter((call) => call.type === 'fetch' && call.args[1]?.method === 'POST').length,
        0
      )
      // The captured browser copy may be cancelled (it is a web page, not a
      // file) but nothing may be handed to Moth.
    })
  })
}
