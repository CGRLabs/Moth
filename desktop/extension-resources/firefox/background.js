/**
 * Moth background service worker (MV3).
 *
 * Responsibilities:
 *  1. In AUTO mode, catch each new browser download, cancel it, and hand the
 *     URL to the running Moth app so the transfer is resumable and throttled.
 *  2. Capture indirect downloads: pages and popups that start a download from
 *     a URL the user never sees. The browser's downloads API is the only place
 *     that knows the real transfer, so the final URL, referrer, cookies for
 *     that URL and the user agent are forwarded to Moth.
 *  3. Provide right-click "Download with Moth" actions for one-off links and
 *     for "Send this page's download to Moth" capture.
 *  4. Keep the toolbar badge showing whether Moth is reachable.
 *
 * Design notes:
 *  - Cancelling a download the user wanted in-browser would be hostile, so AUTO
 *    is opt-in and defaults to off. One-off sends are always available.
 *  - Cookies are read only for the download URL being handed over, and are sent
 *    only to the loopback Moth endpoint.
 *  - `downloads.cancel` needs the id from `onCreated`, so the cancel is always
 *    paired with the id we just received; a cancel failure is logged, not fatal.
 */

const DEFAULTS = {
  port: 24678,
  token: '',
  autoIntercept: false,
  notify: true,
  blacklist: '',
  excludedTypes: ''
}
const PAIRING_ALARM = 'moth-automatic-pairing'
const CAPTURE_ALARM = 'moth-capture-timeout'
const CAPTURE_KEY = 'mothIndirectCapture'
const CAPTURE_TIMEOUT_MS = 45000
const PORT_SCAN_COUNT = 12
// connectionDiagnostics.js, transferPolicy.js and indirect.js are loaded
// before this file by manifest.json.

/** The browser's user agent, or '' where the global is unavailable (tests). */
function userAgent() {
  return (typeof navigator !== 'undefined' && navigator.userAgent) || ''
}

/** Downloads that belong to an armed capture, keyed by download id. */
const captureDownloads = new Map()

async function getConfig() {
  const stored = await chrome.storage.local.get(DEFAULTS)
  return { ...DEFAULTS, ...stored }
}

async function setBadge(text, color) {
  try {
    await chrome.action.setBadgeText({ text })
    if (color) await chrome.action.setBadgeBackgroundColor({ color })
  } catch {
    /* the action may not exist yet during startup */
  }
}

function mothNotify(title, message) {
  try {
    chrome.notifications.create({
      type: 'basic',
      iconUrl: 'icon128.png',
      title,
      message: String(message || '')
    })
  } catch {
    /* notifications are best effort */
  }
}

/** Reports the likely cause when the extension cannot reach Moth. */
async function diagnose(config) {
  return globalThis.MothConnectionDiagnostics.diagnoseConnection(config)
}

/** Retrieves the local pairing token from the Moth app for this signed extension. */
async function pairWithMoth() {
  const config = await getConfig()
  if (config.token && (await diagnose(config)).status === 'connected') return true

  for (let offset = 0; offset < PORT_SCAN_COUNT; offset += 1) {
    const port = DEFAULTS.port + offset
    try {
      const response = await fetch(`http://127.0.0.1:${port}/api/v1/pair`, { method: 'GET' })
      if (!response.ok) continue
      const body = await response.json()
      const pairing = globalThis.MothIndirect.parsePairingResponse(body, port)
      if (!pairing) continue
      await chrome.storage.local.set(pairing)
      return true
    } catch {
      /* The app may not be running yet; the next port or alarm can retry. */
    }
  }
  return false
}

/** Sends one URL to Moth. Resolves to the accepted response. */
async function sendToMOTH(config, payload) {
  const decision = globalThis.MothTransferPolicy.transferDecision(payload, config)
  if (!decision.allowed) {
    const error = new Error(decision.reason)
    error.code = 'POLICY_BLOCKED'
    throw error
  }
  try {
    const response = await fetch(`http://127.0.0.1:${config.port}/ingest`, {
      method: 'POST',
      headers: {
        'content-type': 'application/json',
        'x-moth-token': config.token
      },
      body: JSON.stringify(payload)
    })
    const data = await response.json().catch(() => ({}))
    if (!response.ok || !data.ok) {
      throw new Error(data.error || `HTTP ${response.status}`)
    }
    return data
  } catch (err) {
    await setBadge('!', '#e11d48')
    throw err
  }
}

function guessFilename(url) {
  return globalThis.MothTransferPolicy.filenameForUrl(url)
}

/** Cookies the site would send for `url`, as a Cookie header. */
async function cookieHeaderFor(url) {
  try {
    if (!chrome.cookies?.getAll) return ''
    const cookies = await chrome.cookies.getAll({ url })
    return globalThis.MothIndirect.cookieHeader(cookies)
  } catch {
    /* the cookies permission may be unavailable; hand off without them */
    return ''
  }
}

// --- indirect capture ---------------------------------------------------------

function captureStore() {
  return chrome.storage.session || chrome.storage.local
}

async function getCapture() {
  try {
    const stored = await captureStore().get({ [CAPTURE_KEY]: null })
    return stored[CAPTURE_KEY]
  } catch {
    return null
  }
}

async function setCapture(capture) {
  try {
    await captureStore().set({ [CAPTURE_KEY]: capture })
  } catch {
    /* capture is best effort; the browser download is never at risk */
  }
}

async function clearCapture() {
  try {
    await captureStore().remove(CAPTURE_KEY)
  } catch {
    /* nothing to clear */
  }
}

async function closeCaptureTab(capture) {
  if (capture && capture.tabId != null) {
    try {
      await chrome.tabs.remove(capture.tabId)
    } catch {
      /* the tab may already be gone */
    }
  }
}

async function armCapture(capture) {
  await setCapture(capture)
  try {
    chrome.alarms.create(CAPTURE_ALARM, { delayInMinutes: CAPTURE_TIMEOUT_MS / 60000 })
  } catch {
    /* alarms are optional; the capture still expires by timestamp */
  }
}

/**
 * Hands one browser download to Moth. Returns { sent, reason }.
 * Cancels the browser copy only after Moth accepted it.
 */
async function handoffDownload(item, config, options = {}) {
  const notifyUser = options.notify !== false && config.notify
  const url = globalThis.MothIndirect.finalDownloadUrl(item)
  if (!globalThis.MothIndirect.isHttpUrl(url)) {
    if (notifyUser) {
      mothNotify(
        'Moth cannot fetch this download',
        'The browser generated it locally (blob or data URL), so there is no remote file to hand over.'
      )
    }
    return { sent: false, reason: 'not-http' }
  }
  if (globalThis.MothIndirect.isHtmlMime(item.mime)) {
    if (options.cancel) {
      try {
        await chrome.downloads.cancel(item.id)
      } catch {
        /* the download may already be gone */
      }
    }
    if (notifyUser) {
      mothNotify(
        'Not a file',
        'The server returned a web page (HTML) instead of a file, so nothing was sent to Moth.'
      )
    }
    return { sent: false, reason: 'html' }
  }
  const payload = globalThis.MothIndirect.buildDownloadPayload(item, {
    referer: options.referer,
    cookies: await cookieHeaderFor(url),
    userAgent: userAgent()
  })
  const decision = globalThis.MothTransferPolicy.transferDecision(payload, config)
  if (!decision.allowed) {
    if (notifyUser) mothNotify('Not sent to Moth', decision.reason)
    return { sent: false, reason: decision.reason }
  }
  await sendToMOTH(config, payload)
  if (options.cancel) {
    try {
      await chrome.downloads.cancel(item.id)
    } catch {
      /* a cancel failure is not fatal: Moth already has the URL */
    }
  }
  return { sent: true, payload }
}

/** Resolves a captured download once the browser knows its final URL. */
async function finalizeCapturedDownload(id) {
  if (!captureDownloads.has(id)) return
  captureDownloads.delete(id)
  let item = null
  try {
    ;[item] = await chrome.downloads.search({ id })
  } catch {
    /* the download vanished; nothing to hand over */
  }
  const capture = await getCapture()
  const config = await getConfig()
  if (item) {
    try {
      const result = await handoffDownload(item, config, {
        cancel: true,
        referer: capture?.pageUrl,
        notify: config.notify
      })
      if (result.sent) await setBadge('', '#22c55e')
    } catch (err) {
      console.warn('[Moth] indirect capture failed, leaving the browser download alone:', err)
    }
  }
  await clearCapture()
  await closeCaptureTab(capture)
}

chrome.downloads.onChanged.addListener(async (delta) => {
  if (!delta || !captureDownloads.has(delta.id)) return
  const entry = captureDownloads.get(delta.id)
  if (delta.finalUrl?.current) entry.finalUrl = delta.finalUrl.current
  if (
    entry.finalUrl ||
    delta.state?.current === 'complete' ||
    delta.state?.current === 'interrupted'
  ) {
    await finalizeCapturedDownload(delta.id)
  }
})

/** AUTO mode or an armed capture: take over a download the browser started. */
chrome.downloads.onCreated.addListener(async (item) => {
  const config = await getConfig()
  const capture = await getCapture()
  if (capture && globalThis.MothIndirect.captureClaims(capture, item, Date.now())) {
    captureDownloads.set(item.id, { finalUrl: item.finalUrl || '' })
    if (item.finalUrl) {
      await finalizeCapturedDownload(item.id)
    } else {
      // Give the redirect chain a moment to settle before handing over.
      setTimeout(() => void finalizeCapturedDownload(item.id), 1200)
    }
    return
  }

  if (!config.autoIntercept || !/^https?:/i.test(item.url || '')) return

  // The browser's own name is trusted only when it carries an extension:
  // Chromium derives "pc" from an extension-less URL, which is not a name.
  const browserName = item.filename ? item.filename.split(/[\\/]/).pop() : undefined
  const url = globalThis.MothIndirect.finalDownloadUrl(item)
  const payload = {
    url,
    filename: globalThis.MothTransferPolicy.isUsableFilename(browserName)
      ? browserName
      : guessFilename(url),
    referer: item.referrer || undefined,
    cookies: (await cookieHeaderFor(url)) || undefined,
    userAgent: userAgent() || undefined,
    autoStart: true
  }
  if (globalThis.MothIndirect.isHtmlMime(item.mime)) {
    if (config.notify) {
      mothNotify('Not a file', 'The browser started an HTML download; Moth was not asked to save it.')
    }
    return
  }
  try {
    const result = await globalThis.MothTransferPolicy.handoffAutomaticDownload(
      item,
      config,
      payload,
      (acceptedPayload) => sendToMOTH(config, acceptedPayload),
      (downloadId) => chrome.downloads.cancel(downloadId)
    )
    if (result.cancelled) await setBadge('', '#22c55e')
  } catch (err) {
    console.warn('[Moth] auto-intercept failed, leaving the browser download alone:', err)
  }
})

// --- context menus ------------------------------------------------------------

chrome.runtime.onInstalled.addListener(() => {
  chrome.contextMenus.create({
    id: 'moth-download',
    title: 'Download with Moth',
    contexts: ['link', 'image', 'video', 'audio']
  })
  chrome.contextMenus.create({
    id: 'moth-download-link',
    title: "Send this link's download to Moth",
    contexts: ['link']
  })
  chrome.contextMenus.create({
    id: 'moth-download-page',
    title: "Send this page's download to Moth",
    contexts: ['page']
  })
  chrome.alarms.create(PAIRING_ALARM, { periodInMinutes: 1 })
  void pairWithMoth().then(() => refreshStatus())
})

/**
 * Probes a URL with the browser's own credentials. Only the response headers
 * are read; the body is cancelled so a large file is not downloaded twice.
 */
async function probeUrl(url) {
  try {
    const response = await fetch(url, { credentials: 'include', redirect: 'follow' })
    const contentType = response.headers.get('content-type') || ''
    const finalUrl = response.url || url
    try {
      await response.body?.cancel()
    } catch {
      /* body already consumed or unavailable */
    }
    return { ok: response.ok, status: response.status, contentType, finalUrl }
  } catch {
    return null
  }
}

/** Opens `url` in a background tab and forwards whichever download it starts. */
async function captureDownloadFrom(url, pageUrl, config) {
  await armCapture({
    pageUrl: pageUrl || url,
    linkUrl: url,
    tabId: null,
    startedAt: Date.now()
  })
  let tab = null
  try {
    tab = await chrome.tabs.create({ url, active: false })
  } catch {
    /* no tab available; the capture will expire */
  }
  const capture = await getCapture()
  if (capture && tab && tab.id != null) {
    await setCapture({ ...capture, tabId: tab.id })
  }
  if (config.notify) {
    mothNotify(
      'Watching for the download',
      `Opened ${url} in the background. The real download will be sent to Moth when the browser starts it.`
    )
  }
}

/** "Send this link's download to Moth": probe first, then fall back to a tab. */
async function sendLinkDownload(info, tab, config) {
  const linkUrl = info.linkUrl || ''
  const pageUrl = info.frameUrl || info.pageUrl || tab?.url || ''
  if (!/^https?:/i.test(linkUrl)) {
    if (config.notify) mothNotify('Not sent to Moth', 'Only http and https links can be handed over.')
    return
  }
  const probe = await probeUrl(linkUrl)
  if (probe && probe.ok && !globalThis.MothIndirect.isHtmlContentType(probe.contentType)) {
    const payload = {
      url: probe.finalUrl,
      filename: guessFilename(probe.finalUrl),
      referer: pageUrl || undefined,
      cookies: (await cookieHeaderFor(probe.finalUrl)) || undefined,
      userAgent: userAgent() || undefined,
      autoStart: true
    }
    try {
      await sendToMOTH(config, payload)
      if (config.notify) mothNotify('Sent to Moth', probe.finalUrl)
      return
    } catch (err) {
      if (err?.code === 'POLICY_BLOCKED') return
      /* Fall through to the tab capture: the probe may have been misleading. */
    }
  }
  if (probe && globalThis.MothIndirect.isHtmlContentType(probe.contentType) && config.notify) {
    mothNotify(
      'That link is a web page',
      'The server returned HTML, not a file. Opening it in the background to catch the real download…'
    )
  }
  await captureDownloadFrom(linkUrl, pageUrl, config)
}

/** "Send this page's download to Moth": reopen the page and catch its download. */
async function capturePageDownload(tab, config) {
  const pageUrl = tab?.url || ''
  if (!/^https?:/i.test(pageUrl)) {
    if (config.notify) mothNotify('Not sent to Moth', 'This page cannot start a download Moth could fetch.')
    return
  }
  await captureDownloadFrom(pageUrl, pageUrl, config)
}

chrome.contextMenus.onClicked.addListener(async (info, tab) => {
  const config = await getConfig()
  if (info.menuItemId === 'moth-download-link') {
    await sendLinkDownload(info, tab, config)
    return
  }
  if (info.menuItemId === 'moth-download-page') {
    await capturePageDownload(tab, config)
    return
  }
  if (info.menuItemId !== 'moth-download') return
  const mediaType = info.mediaType
  const pageUrl = info.frameUrl || info.pageUrl || tab?.url || ''
  const clickedUrl = mediaType ? (info.srcUrl || info.linkUrl || '') : (info.linkUrl || info.srcUrl || '')
  const isManifest = /\.(m3u8|mpd)(?:$|[?#])/i.test(clickedUrl)
  const directUrl = /^https?:/i.test(clickedUrl) && !isManifest ? clickedUrl : ''
  const format = mediaType === 'audio' ? 'audio' : mediaType === 'video' || isManifest ? 'video' : undefined
  const url = directUrl || (format && /^https?:/i.test(pageUrl) ? pageUrl : '')
  if (!url) return
  const decision = globalThis.MothTransferPolicy.transferDecision(
    { url, referer: pageUrl },
    config
  )
  if (!decision.allowed) {
    if (config.notify) mothNotify('Not sent to Moth', decision.reason)
    return
  }
  // The worker cannot read the DOM, so it asks the tab's content script for
  // page metadata. That keeps one implementation (pageMeta.js) for both the
  // badge and the menu path; a missing content script just sends bare.
  let media
  try {
    if (tab && tab.id != null) {
      const message = { type: 'moth-page-meta', url }
      const reply = Number.isInteger(info.frameId)
        ? await chrome.tabs.sendMessage(tab.id, message, { frameId: info.frameId })
        : await chrome.tabs.sendMessage(tab.id, message)
      if (reply && reply.media) media = reply.media
    }
  } catch {
    /* no content script on this page (e.g. chrome://); send without media */
  }
  try {
    await sendToMOTH(config, {
      url,
      filename: directUrl ? guessFilename(directUrl) : undefined,
      referer: pageUrl || undefined,
      cookies: (await cookieHeaderFor(url)) || undefined,
      userAgent: userAgent() || undefined,
      autoStart: true,
      media,
      ...(format && !directUrl ? { format } : {})
    })
    if (config.notify) {
      mothNotify('Sent to Moth', directUrl || `Resolving media from ${pageUrl}`)
    }
  } catch (err) {
    if (err?.code === 'POLICY_BLOCKED') return
    // The app is probably closed: hand the URL to the OS, which cold-starts
    // Moth and queues the download. Same deep link the badge path uses
    // (see mediaProbe.js `buildDeepLink`); duplicated here because workers
    // cannot import page-context modules.
    let launched = false
    try {
      if (tab && tab.id != null && /^https?:/i.test(url)) {
        const formatParam = format && !directUrl ? `&format=${format}` : ''
        const link = `moth://download?url=${encodeURIComponent(url)}${formatParam}`
        await chrome.tabs.update(tab.id, { url: link })
        launched = true
      }
    } catch {
      /* no tab to hand over, or the OS refused; fall through to notify */
    }
    if (config.notify) {
      mothNotify(
        launched ? 'Opening Moth…' : 'Moth is not running',
        launched ? (directUrl || `Resolving media from ${pageUrl}`) : String(err.message || err)
      )
    }
  }
})

/** Keep the badge honest about reachability. */
async function refreshStatus() {
  const config = await getConfig()
  const result = await diagnose(config)
  const ok = result.status === 'connected'
  await setBadge(
    ok ? '' : result.status === 'missing-token' ? '?' : '!',
    ok ? '#22c55e' : result.status === 'missing-token' ? '#64748b' : '#e11d48'
  )
  return { ...result, ok, configured: Boolean(config.token) }
}

chrome.runtime.onStartup.addListener(() => {
  chrome.alarms.create(PAIRING_ALARM, { periodInMinutes: 1 })
  void pairWithMoth().then(() => refreshStatus())
})
chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name === PAIRING_ALARM) {
    void pairWithMoth().then(() => refreshStatus())
    return
  }
  if (alarm.name === CAPTURE_ALARM) {
    void (async () => {
      const capture = await getCapture()
      if (!capture) return
      await clearCapture()
      await closeCaptureTab(capture)
      const config = await getConfig()
      if (config.notify) {
        mothNotify(
          'No download appeared',
          'The page did not start a download in time, so nothing was sent to Moth.'
        )
      }
    })()
  }
})
chrome.runtime.onMessage.addListener((message, _sender, sendResponse) => {
  if (message?.type === 'status') {
    void pairWithMoth().then(() => refreshStatus()).then(sendResponse)
    return true
  }
  if (message?.type === 'send') {
    const config = message.config
    void sendToMOTH(config, message.payload)
      .then((data) => sendResponse({ ok: true, data }))
      .catch((err) => sendResponse({
        ok: false,
        code: err?.code ?? 'REQUEST_FAILED',
        error: String(err.message || err)
      }))
    return true
  }
  if (message?.type === 'probe') {
    void diagnose(message.config)
      .then((result) => sendResponse({ ...result, ok: result.status === 'connected' }))
    return true
  }
  if (message?.type === 'check-policy') {
    const config = message.config ?? {}
    const decision = globalThis.MothTransferPolicy.transferDecision(message.payload ?? {}, config)
    sendResponse(decision)
    return false
  }
  return false
})
