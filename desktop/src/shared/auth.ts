/**
 * Authentication helpers shared by the renderer and the (future) main-process
 * credential handling.
 *
 * Kept pure and side-effect free so they can be unit-tested in the node
 * environment without a DOM.
 */

/**
 * Builds a `Basic` Authorization header value from a username/password pair.
 *
 * Returns `null` when both are empty, so callers can treat "no credentials"
 * uniformly. Uses UTF-8 encoding (RFC 7617) so non-ASCII passwords survive.
 */
export function basicAuthHeader(username: string, password: string): string | null {
  if (username.trim() === '' && password === '') return null
  const credentials = `${username}:${password}`
  let encoded: string
  try {
    encoded = btoa(unescape(encodeURIComponent(credentials)))
  } catch {
    return null
  }
  return `Basic ${encoded}`
}

/**
 * Merges a Basic auth header into an existing headers record.
 *
 * Returns a new object; the input is never mutated. When `auth` is null the
 * original headers are returned unchanged (by reference) so callers can skip
 * redundant work.
 */
export function mergeAuthHeaders(
  headers: Record<string, string> | undefined,
  auth: string | null
): Record<string, string> | undefined {
  if (auth === null) return headers
  return { ...(headers ?? {}), Authorization: auth }
}
