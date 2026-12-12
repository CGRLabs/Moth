/*
 * Pure helpers for handing browser-initiated downloads to Moth.
 *
 * A "direct" link is one the user can see: right-click, copy link, paste.
 * An "indirect" download is started by a page or popup, often from a URL the
 * user never sees (blob:, data:, a one-shot token URL, or a redirect chain).
 * The browser is the only component that knows the real transfer, so the
 * worker listens to chrome.downloads and forwards what the browser resolved:
 * the final URL, the referrer, cookies for that URL and the user agent.
 *
 * Everything here is pure so `node --test` can cover the decisions without a
 * browser. Runtime wiring lives in service-worker.js / background.js.
 */

;(function installMothIndirect(root) {
  /** Temporary suffixes browsers use while a download is still in flight. */
  const PARTIAL_SUFFIXES = [
    '.crdownload',
    '.part',
    '.partial',
    '.download',
    '.tmp',
    '.opdownload'
  ]

  /** Longest cookie header the Moth ingest endpoint accepts. */
  const MAX_COOKIE_HEADER = 8192

  function isHttpUrl(url) {
    return /^https?:\/\//i.test(String(url || ''))
  }

  /** Schemes the browser can generate locally; Moth cannot fetch those. */
  function isIndirectUrl(url) {
    return /^(blob|data|filesystem):/i.test(String(url || ''))
  }

  /**
   * The URL Moth should fetch. `finalUrl` is the post-redirect address the
   * browser actually downloaded from; it is only populated once the browser
   * knows it, so fall back to the initiating URL.
   */
  function finalDownloadUrl(item) {
    const finalUrl = String(item?.finalUrl || '')
    if (isHttpUrl(finalUrl)) return finalUrl
    const url = String(item?.url || '')
    if (isHttpUrl(url)) return url
    return finalUrl || url
  }

  /** True when the download did not start from a plain visible http(s) link. */
  function isIndirectDownload(item) {
    if (!item) return false
    if (isIndirectUrl(item.url) || isIndirectUrl(item.finalUrl)) return true
    const url = String(item.url || '')
    const finalUrl = String(item.finalUrl || '')
    return Boolean(finalUrl && url && finalUrl !== url)
  }

  function isHtmlMime(mime) {
    const value = String(mime || '').split(';')[0].trim().toLowerCase()
    return value === 'text/html' || value === 'application/xhtml+xml'
  }

  function isHtmlContentType(contentType) {
    return isHtmlMime(contentType)
  }

  /** Joins cookie objects into a Cookie header, bounded by the ingest limit. */
  function cookieHeader(cookies) {
    if (!Array.isArray(cookies)) return ''
    const parts = []
    for (const cookie of cookies) {
      if (!cookie || typeof cookie.name !== 'string' || typeof cookie.value !== 'string') continue
      if (!cookie.name) continue
      parts.push(`${cookie.name}=${cookie.value}`)
    }
    const header = parts.join('; ')
    return header.length > MAX_COOKIE_HEADER ? header.slice(0, MAX_COOKIE_HEADER) : header
  }

  /**
   * Validates the extension-only pairing response. Automatic pairing is a
   * security boundary: the token must be the 64-hex pairing token and the
   * response must describe the port we asked, or nothing is stored.
   */
  function parsePairingResponse(body, port) {
    const pairing = body?.data
    if (body?.ok !== true || !pairing) return null
    if (Number(pairing.port) !== Number(port)) return null
    if (!/^[a-f0-9]{64}$/i.test(String(pairing.token || ''))) return null
    return { port: Number(pairing.port), token: String(pairing.token) }
  }

  /** Best filename the browser already chose, when it is a real name. */
  function browserFilename(item) {
    const raw = item?.filename ? String(item.filename).split(/[\\/]/).pop() : ''
    const policy = root.MothTransferPolicy
    if (policy && typeof policy.isUsableFilename === 'function') {
      return policy.isUsableFilename(raw) ? raw : undefined
    }
    return /\.[a-z0-9]{1,12}$/i.test(raw) ? raw : undefined
  }

  /** Filename fallback from the final URL when the browser named nothing. */
  function guessedFilename(item) {
    const policy = root.MothTransferPolicy
    if (!policy || typeof policy.filenameForUrl !== 'function') return undefined
    return policy.filenameForUrl(finalDownloadUrl(item))
  }

  /** The /ingest payload for a browser download. */
  function buildDownloadPayload(item, extras = {}) {
    const payload = {
      url: finalDownloadUrl(item),
      filename: browserFilename(item) || guessedFilename(item),
      referer: item?.referrer || extras.referer || undefined,
      cookies: extras.cookies || undefined,
      userAgent: extras.userAgent || undefined,
      autoStart: true
    }
    for (const key of Object.keys(payload)) {
      if (payload[key] === undefined || payload[key] === '') delete payload[key]
    }
    return payload
  }

  /** A capture armed by "Send this page's download to Moth". */
  function captureIsFresh(capture, now, timeoutMs = 45000) {
    if (!capture || typeof capture.startedAt !== 'number') return false
    return now - capture.startedAt >= 0 && now - capture.startedAt <= timeoutMs
  }

  /**
   * Whether a browser download belongs to an armed capture. The downloads API
   * does not expose the originating tab, so a capture claims the next
   * download inside its time window; a matching referrer is preferred but not
   * required (popup-initiated downloads often omit it).
   */
  function captureClaims(capture, item, now) {
    if (!captureIsFresh(capture, now)) return false
    if (!item) return false
    if (isIndirectUrl(item.url) || isIndirectUrl(item.finalUrl)) return true
    if (!capture.pageUrl) return true
    const referrer = String(item.referrer || '')
    if (!referrer) return true
    try {
      return new URL(referrer).origin === new URL(capture.pageUrl).origin
    } catch {
      return true
    }
  }

  function hasPartialSuffix(filename) {
    const lower = String(filename || '').toLowerCase()
    return PARTIAL_SUFFIXES.some((suffix) => lower.endsWith(suffix))
  }

  root.MothIndirect = {
    MAX_COOKIE_HEADER,
    PARTIAL_SUFFIXES,
    browserFilename,
    buildDownloadPayload,
    captureClaims,
    captureIsFresh,
    cookieHeader,
    finalDownloadUrl,
    guessedFilename,
    hasPartialSuffix,
    isHtmlContentType,
    isHtmlMime,
    isHttpUrl,
    isIndirectDownload,
    isIndirectUrl,
    parsePairingResponse
  }
})(globalThis)
