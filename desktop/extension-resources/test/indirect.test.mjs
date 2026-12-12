/**
 * Pure-logic tests for indirect download detection, header assembly and
 * automatic pairing. Runs against both shipped copies (chrome/, firefox/).
 */
import { describe, it } from 'node:test'
import assert from 'node:assert/strict'
import { readFile } from 'node:fs/promises'
import { runInNewContext } from 'node:vm'

const browsers = ['chrome', 'firefox']

async function loadHelpers(browser) {
  const base = new URL(`../${browser}/`, import.meta.url)
  const context = { URL }
  for (const filename of ['transferPolicy.js', 'indirect.js']) {
    runInNewContext(await readFile(new URL(filename, base), 'utf8'), context)
  }
  return context.MothIndirect
}

for (const browser of browsers) {
  describe(`indirect download helpers (${browser})`, () => {
    it('prefers the browser-resolved final URL', async () => {
      const helper = await loadHelpers(browser)
      assert.equal(
        helper.finalDownloadUrl({ url: 'https://start.test/a', finalUrl: 'https://cdn.test/real.bin' }),
        'https://cdn.test/real.bin'
      )
      assert.equal(helper.finalDownloadUrl({ url: 'https://start.test/a' }), 'https://start.test/a')
      // A blob URL stays blob: Moth can never fetch it.
      assert.equal(
        helper.finalDownloadUrl({ url: 'blob:https://page.test/1234' }),
        'blob:https://page.test/1234'
      )
    })

    it('recognises downloads the user never saw as a link', async () => {
      const helper = await loadHelpers(browser)
      assert.equal(helper.isIndirectDownload({ url: 'blob:https://page.test/1' }), true)
      assert.equal(helper.isIndirectDownload({ url: 'data:application/octet-stream;base64,AA' }), true)
      assert.equal(
        helper.isIndirectDownload({ url: 'https://start.test/a', finalUrl: 'https://cdn.test/b' }),
        true
      )
      assert.equal(helper.isIndirectDownload({ url: 'https://start.test/a' }), false)
      assert.equal(helper.isIndirectUrl('filesystem:https://page.test/temp/x'), true)
      assert.equal(helper.isIndirectUrl('https://page.test/x'), false)
    })

    it('detects HTML responses so a web page is never saved as a file', async () => {
      const helper = await loadHelpers(browser)
      assert.equal(helper.isHtmlMime('text/html; charset=utf-8'), true)
      assert.equal(helper.isHtmlMime('application/xhtml+xml'), true)
      assert.equal(helper.isHtmlMime('application/octet-stream'), false)
      assert.equal(helper.isHtmlMime('video/mp4'), false)
      assert.equal(helper.isHtmlMime(undefined), false)
      assert.equal(helper.isHtmlContentType('text/html'), true)
      assert.equal(helper.isHtmlContentType('application/pdf'), false)
    })

    it('joins cookies into a bounded Cookie header', async () => {
      const helper = await loadHelpers(browser)
      assert.equal(
        helper.cookieHeader([
          { name: 'sid', value: 'abc' },
          { name: 'theme', value: 'dark' }
        ]),
        'sid=abc; theme=dark'
      )
      assert.equal(helper.cookieHeader([]), '')
      assert.equal(helper.cookieHeader(undefined), '')
      assert.equal(
        helper.cookieHeader([{ name: '', value: 'x' }, { name: 'ok', value: '1' }, null]),
        'ok=1'
      )
      assert.ok(helper.cookieHeader([{ name: 'big', value: 'x'.repeat(9000) }]).length <= 8192)
    })

    it('validates the automatic pairing response before storing a token', async () => {
      const helper = await loadHelpers(browser)
      const token = 'a'.repeat(64)
      const pairing = helper.parsePairingResponse({ ok: true, data: { port: 24678, token } }, 24678)
      assert.equal(pairing?.port, 24678)
      assert.equal(pairing?.token, token)
      assert.equal(helper.parsePairingResponse({ ok: true, data: { port: 24679, token } }, 24678), null)
      assert.equal(helper.parsePairingResponse({ ok: true, data: { port: 24678, token: 'short' } }, 24678), null)
      assert.equal(helper.parsePairingResponse({ ok: false, data: { port: 24678, token } }, 24678), null)
      assert.equal(helper.parsePairingResponse(null, 24678), null)
    })

    it('builds an ingest payload with the real URL, referer and headers', async () => {
      const helper = await loadHelpers(browser)
      const payload = helper.buildDownloadPayload(
        {
          url: 'https://start.test/download',
          finalUrl: 'https://cdn.test/setup.exe',
          filename: 'C:\\Downloads\\setup.exe',
          referrer: 'https://page.test/'
        },
        { cookies: 'sid=abc', userAgent: 'MothTest/1.0' }
      )
      assert.deepEqual({ ...payload }, {
        url: 'https://cdn.test/setup.exe',
        filename: 'setup.exe',
        referer: 'https://page.test/',
        cookies: 'sid=abc',
        userAgent: 'MothTest/1.0',
        autoStart: true
      })
    })

    it('omits names the URL does not actually provide', async () => {
      const helper = await loadHelpers(browser)
      const payload = helper.buildDownloadPayload({
        url: 'https://host.test/download/pc/',
        filename: 'C:\\Downloads\\pc'
      })
      assert.equal(payload.url, 'https://host.test/download/pc/')
      assert.equal(payload.filename, undefined)
      assert.equal(payload.cookies, undefined)
    })

    it('claims a download only inside a fresh capture window', async () => {
      const helper = await loadHelpers(browser)
      const now = Date.now()
      const capture = { pageUrl: 'https://page.test/', startedAt: now - 1000 }
      assert.equal(helper.captureClaims(capture, { url: 'https://cdn.test/a.bin' }, now), true)
      assert.equal(helper.captureClaims(capture, { url: 'https://cdn.test/a.bin' }, now + 60000), false)
      assert.equal(helper.captureClaims(null, { url: 'https://cdn.test/a.bin' }, now), false)
      const otherSite = { pageUrl: 'https://page.test/', startedAt: now }
      assert.equal(
        helper.captureClaims(
          otherSite,
          { url: 'https://cdn.test/a.bin', referrer: 'https://other.test/' },
          now
        ),
        false
      )
    })

    it('ignores browser partial-file suffixes', async () => {
      const helper = await loadHelpers(browser)
      for (const name of ['a.crdownload', 'a.part', 'a.partial', 'a.tmp', 'a.opdownload']) {
        assert.equal(helper.hasPartialSuffix(name), true, name)
      }
      assert.equal(helper.hasPartialSuffix('a.exe'), false)
      assert.equal(helper.hasPartialSuffix('a.EXE.CRDOWNLOAD'), true)
    })
  })
}
