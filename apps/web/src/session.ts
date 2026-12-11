// SPDX-License-Identifier: Apache-2.0
import { maybeProjectId } from './registry'

const SESSION_KEY = 'korestra.session'
const TENANT_KEY = 'korestra.tenant'
/// Shared mode used to keep the bearer here. It is an HttpOnly cookie now.
/// This flag only remembers that a
/// sign-in happened in this tab; it is not a credential.
const SIGNED_IN = 'korestra.signed-in'
const SHARED_KEY = 'korestra.shared.session'
// This page's shared sign-in. Not written to localStorage: the durable copy
// is the HttpOnly cookie. The value stays in memory so the next request can
// send `x-korestra-session` before that cookie is on the wire (tests, and the
// request that follows sign-in).
let memorySession: string | null = null

// Reactive session store: sessionStorage is not reactive, but the UI must
// re-render when a re-bootstrap replaces a stale session (e.g. after
// `korestra serve` restart). Subscribers fire on every session change.
const sessionListeners = new Set<() => void>()
function notifySessionChange() {
  sessionListeners.forEach((listener) => listener())
}
export function subscribeSession(listener: () => void): () => void {
  sessionListeners.add(listener)
  return () => sessionListeners.delete(listener)
}

// The launcher hands the browser a one-use nonce via URL FRAGMENT (#bootstrap=...).
// Fragments are never sent to servers, never in Referer, never in access logs.
// We read it ONCE, exchange it via POST for a session capability, then drop it
// from the URL so it cannot linger in history.
export function extractBootstrapNonce(): string | null {
  const hash = window.location.hash
  const match = /(?:^|#|&)bootstrap=([^&]+)/.exec(hash)
  return match ? match[1] : null
}

// Shared mode hands the browser its session the same way, and for the same
// reasons: `#session=...` after a completed sign-in elsewhere. A fragment is never
// sent to the server, never appears in an access log and never leaks through
// Referer — the one difference from local mode is that what arrives is
// already a session rather than a nonce to exchange.
export function extractSharedSession(): string | null {
  const match = /(?:^|#|&)session=([^&]+)/.exec(window.location.hash)
  return match ? match[1] : null
}

export function clearBootstrapFragment() {
  history.replaceState(null, '', window.location.pathname + window.location.search)
}

export function getStoredSession(): string | null {
  return sessionStorage.getItem(SESSION_KEY) ?? memorySession ?? storedShared()
}

function storedShared(): string | null {
  try {
    return localStorage.getItem(SHARED_KEY)
  } catch {
    return null
  }
}

/** Remember that this tab signed in. The durable credential is the cookie. */
export function storeSharedSession(session?: string) {
  sessionStorage.removeItem(SESSION_KEY)
  sessionStorage.removeItem(TENANT_KEY)
  sessionStorage.setItem(SIGNED_IN, '1')
  memorySession = session && session !== 'cookie' ? session : null
  try {
    localStorage.removeItem(SHARED_KEY)
  } catch {
    /* storage unavailable */
  }
  notifySessionChange()
}

/** Whether this page holds a shared-mode sign-in. */
export function hasSharedSession(): boolean {
  return sessionStorage.getItem(SIGNED_IN) === '1' || storedShared() !== null
}

export interface BootstrapResult {
  session: string
  tenant_id: string
}

async function exchangeNonce(nonce: string): Promise<BootstrapResult> {
  const res = await fetch('/api/v1/bootstrap', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    // Same-origin POST: browser sends a local Origin header; the server
    // enforces Host/Origin/CSRF and one-use nonce semantics.
    body: JSON.stringify({ nonce }),
  })
  if (!res.ok) throw new Error(`bootstrap failed: ${res.status}`)
  return res.json()
}

/// `/api/v1/auth/me` puts the address under `account`, not at the top.
/// A 200 with that address is a live cookie session.
async function signedInAccount(res: Response): Promise<boolean> {
  const body = (await res.json().catch(() => null)) as {
    email?: unknown
    account?: { email?: unknown }
  } | null
  const email = body?.account?.email ?? body?.email
  return typeof email === 'string' && email.includes('@')
}

// Full secure bootstrap: a fresh launch link ALWAYS wins (it means `korestra serve`
// was (re)started and any previously stored session is stale — sessions live
// only in the running server). Honor an existing session only when no nonce
// is present; fail honestly (null) when neither exists.
export async function bootstrapSession(): Promise<string | null> {
  // Shared mode first: a fresh `#session=` means someone just completed a
  // login, and that must win over anything already in storage — it may be a
  // different person at the same browser.
  const shared = extractSharedSession()
  if (shared) {
    clearBootstrapFragment()
    // An older server put the token in the fragment. Keep it for this tab
    // only, and drop any copy that was stored across tabs.
    sessionStorage.setItem(SESSION_KEY, shared)
    sessionStorage.setItem(SIGNED_IN, '1')
    try {
      localStorage.removeItem(SHARED_KEY)
    } catch {
      /* storage unavailable */
    }
    notifySessionChange()
    return shared
  }
  const nonce = extractBootstrapNonce()
  if (nonce) {
    const result = await exchangeNonce(nonce)
    clearBootstrapFragment()
    sessionStorage.setItem(SESSION_KEY, result.session)
    sessionStorage.setItem(TENANT_KEY, result.tenant_id)
    notifySessionChange()
    return result.session
  }
  const existing = getStoredSession()
  if (existing) return existing
  if (sessionStorage.getItem(SIGNED_IN) === '1') return 'cookie'
  try {
    const me = await fetch('/api/v1/auth/me', { credentials: 'include' })
    if (me.ok && (await signedInAccount(me))) {
      sessionStorage.setItem(SIGNED_IN, '1')
      notifySessionChange()
      return 'cookie'
    }
  } catch {
    /* the service is down, or this is local mode: fall through */
  }
  // Local mode: opening the address is enough — ask the server for the
  // session (it answers only a same-origin page). Shared mode has no such
  // route, and a person signs in instead.
  return acquireLocalSession()
}

/** `POST /api/v1/session` (local mode). `null` when refused or absent. */
export async function acquireLocalSession(): Promise<string | null> {
  try {
    const res = await fetch('/api/v1/session', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: '{}',
    })
    if (!res.ok) return null
    const body = (await res.json()) as Partial<BootstrapResult>
    if (!body.session) return null
    sessionStorage.setItem(SESSION_KEY, body.session)
    if (body.tenant_id) sessionStorage.setItem(TENANT_KEY, body.tenant_id)
    notifySessionChange()
    return body.session
  } catch {
    return null
  }
}

// Pasting a NEW launch link into an already-open tab is a same-document
// navigation: the page does not reload, only `hashchange` fires. The app must
// re-run bootstrap in that case or the fresh nonce is silently ignored.
// Returns an unsubscribe function.
export function onBootstrapNonce(callback: () => void): () => void {
  const handler = () => {
    if (extractBootstrapNonce() || extractSharedSession()) callback()
  }
  window.addEventListener('hashchange', handler)
  return () => window.removeEventListener('hashchange', handler)
}

// Session-bearing fetch wrapper used by all API calls.
export async function apiFetch(path: string, init: RequestInit = {}, session?: string | null): Promise<Response> {
  path = withProject(path)
  const send = (s: string | null) => {
    const headers = new Headers(init.headers)
    if (s && s !== 'cookie') headers.set('x-korestra-session', s)
    if (init.body && !headers.has('content-type')) {
      headers.set('content-type', 'application/json')
    }
    return fetch(path, { ...init, headers, credentials: 'include' })
  }
  const res = await send(session ?? getStoredSession())
  // A session the server no longer knows (a restart rotated it): in local
  // mode get the current one and ask once more. A shared-mode sign-in that
  // ended is cleared, so the page asks the person to sign in.
  if (res.status === 401 && session === undefined) {
    if (hasSharedSession()) {
      clearSession()
      return res
    }
    const fresh = await acquireLocalSession()
    if (fresh) return send(fresh)
    clearSession()
  }
  return res
}

/// Routes that belong to a project in shared mode without naming it in their
/// path (the chat model list, MCP servers, tools): the selected project rides
/// along as `?project=`. Local mode
/// ignores it.
const PROJECT_SCOPED = ['/api/v1/models', '/api/v1/tools', '/api/v1/mcp-servers', '/api/v1/variables']

export function withProject(path: string): string {
  const [route] = path.split('?')
  if (!PROJECT_SCOPED.some((p) => route === p || route.startsWith(`${p}/`))) return path
  if (/[?&]project=/.test(path)) return path
  const project = sessionStorage.getItem('korestra.review.project') ?? maybeProjectId()
  if (!project) return path
  return `${path}${path.includes('?') ? '&' : '?'}project=${encodeURIComponent(project)}`
}

async function postJson(
  path: string,
  body: unknown,
  session?: string | null,
  extraHeaders?: Record<string, string>,
): Promise<Response> {
  const headers = new Headers({ 'content-type': 'application/json', ...extraHeaders })
  const s = session === undefined ? getStoredSession() : session
  if (s && s !== 'cookie') headers.set('x-korestra-session', s)
  return fetch(path, { method: 'POST', headers, body: JSON.stringify(body), credentials: 'include' })
}

const COOKIE_TRANSPORT = { 'x-korestra-session-transport': 'cookie' }

/** What a failed account request says, in words. */
export async function problemOf(res: Response): Promise<string> {
  try {
    const body = await res.json()
    return body.detail || body.error || `request failed (${res.status})`
  } catch {
    return `request failed (${res.status})`
  }
}

/** Shared mode: sign in with an email and a password. */
export async function signInWithPassword(email: string, password: string): Promise<void> {
  const res = await postJson('/api/v1/auth/login', { email, password }, null, COOKIE_TRANSPORT)
  if (!res.ok) throw new Error(await problemOf(res))
  const body = await res.json()
  storeSharedSession(body.session ?? 'cookie')
}

/** Shared mode, when the server allows it: a new account. */
export async function signUp(body: {
  email: string
  password: string
  name?: string
  /** What fields another package adds to sign-up hold. */
  [more: string]: string | undefined
}): Promise<void> {
  const res = await postJson('/api/v1/auth/signup', body, null, COOKIE_TRANSPORT)
  if (!res.ok) throw new Error(await problemOf(res))
  storeSharedSession((await res.json()).session ?? 'cookie')
}

/** The first administrator, while nobody has an account: the setup code
 *  the server printed when it started authorizes it. Signed in at once. */
export async function setUp(body: {
  setup_code: string
  email: string
  password: string
  name?: string
  org_name?: string
}): Promise<void> {
  const res = await postJson('/api/v1/auth/setup', body, null, COOKIE_TRANSPORT)
  if (!res.ok) throw new Error(await problemOf(res))
  storeSharedSession((await res.json()).session ?? 'cookie')
}

/** Accept an invitation, as the signed-in account or as a new one. */
export async function acceptInvite(
  token: string,
  body: { email?: string; password?: string; name?: string },
): Promise<void> {
  const res = await postJson(
    `/api/v1/auth/invite/${encodeURIComponent(token)}/accept`,
    body,
    undefined,
    COOKIE_TRANSPORT,
  )
  if (!res.ok) throw new Error(await problemOf(res))
  storeSharedSession((await res.json()).session ?? 'cookie')
}

/** Choose a new password with a reset link. */
export async function resetPassword(token: string, password: string): Promise<void> {
  const res = await postJson(`/api/v1/auth/reset/${encodeURIComponent(token)}`, { password }, null)
  if (!res.ok) throw new Error(await problemOf(res))
}

/** A token handed to this page in the URL fragment (`#invite=…`, `#reset=…`). */
export function fragmentToken(kind: 'invite' | 'reset'): string | null {
  const match = new RegExp(`(?:^|#|&)${kind}=([^&]+)`).exec(window.location.hash)
  return match ? decodeURIComponent(match[1]) : null
}


// Ends the session on the SERVER first. Clearing local storage alone would
// leave a live capability behind that anyone with the value could still use.
export async function signOut(): Promise<void> {
  try {
    await apiFetch('/api/v1/auth/logout', { method: 'POST' })
  } finally {
    clearSession()
  }
}

export function clearSession() {
  memorySession = null
  sessionStorage.removeItem(SESSION_KEY)
  sessionStorage.removeItem(TENANT_KEY)
  sessionStorage.removeItem(SIGNED_IN)
  try {
    localStorage.removeItem(SHARED_KEY)
  } catch {
    /* storage unavailable: nothing kept there */
  }
  notifySessionChange()
}
