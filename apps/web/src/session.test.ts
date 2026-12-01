// SPDX-License-Identifier: Apache-2.0
import { describe, it, expect, beforeEach, vi } from 'vitest'
import {
  extractBootstrapNonce,
  clearBootstrapFragment,
  bootstrapSession,
  apiFetch,
  clearSession,
  getStoredSession,
} from './session'
// The installation's one project, after the mocks.
import './one-project'

function setHash(hash: string) {
  window.location.hash = hash
}

describe('session bootstrap (real one-use semantics against mocked fetch)', () => {
  beforeEach(() => {
    clearSession()
    vi.restoreAllMocks()
    window.history.replaceState(null, '', '/')
  })

  it('reads nonce from fragment only, never from query string', () => {
    setHash('#bootstrap=abc')
    expect(extractBootstrapNonce()).toBe('abc')
    clearBootstrapFragment()
    expect(extractBootstrapNonce()).toBeNull()
    // negative case: a nonce placed in the query string must NOT be honored
    window.history.replaceState(null, '', '/?bootstrap=evil')
    expect(extractBootstrapNonce()).toBeNull()
  })

  it('exchanges nonce via POST and drops the fragment afterwards', async () => {
    setHash('#bootstrap=nonce-1')
    const fetchMock = vi.fn(async () =>
      new Response(JSON.stringify({ session: 'sess-1', tenant_id: 't-1' }), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      }),
    )
    vi.stubGlobal('fetch', fetchMock)

    const session = await bootstrapSession()
    expect(session).toBe('sess-1')
    // POST method, JSON body — never a query string
    const call = fetchMock.mock.calls[0] as unknown as [string, RequestInit]
    const url = call[0]
    const init = call[1]
    expect(url).toBe('/api/v1/bootstrap')
    expect(init.method).toBe('POST')
    expect(url).not.toContain('?')
    // fragment cleared from history
    expect(window.location.hash).toBe('')
  })

  it('server rejects replayed nonce: session stays null (no fake success)', async () => {
    // negative case: replayed bootstrap token -> 403 -> honest failure
    setHash('#bootstrap=replayed')
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => new Response('{"error":"forbidden"}', { status: 403 })),
    )
    await expect(bootstrapSession()).rejects.toThrow('bootstrap failed: 403')
    expect(sessionStorage.getItem('korestra.session')).toBeNull()
  })

  it('apiFetch attaches the stored session header', async () => {
    sessionStorage.setItem('korestra.session', 'sess-9')
    const fetchMock = vi.fn(async () => new Response('[]', { status: 200 }))
    vi.stubGlobal('fetch', fetchMock)
    await apiFetch('/api/v1/projects')
    const call = fetchMock.mock.calls[0] as unknown as [string, RequestInit]
    const headers = call[1].headers as Headers
    expect(headers.get('x-korestra-session')).toBe('sess-9')
  })
})

describe('shared-mode session', () => {
  beforeEach(() => {
    sessionStorage.clear()
    // A shared-mode sign-in is kept across tabs.
    localStorage.clear()
    history.replaceState(null, '', '/')
  })

  it('takes the session out of the fragment and drops it from the URL', async () => {
    history.replaceState(null, '', '/#session=' + 'a'.repeat(64))
    const session = await bootstrapSession()
    expect(session).toBe('a'.repeat(64))
    expect(getStoredSession()).toBe('a'.repeat(64))
    expect(localStorage.getItem('korestra.shared.session')).toBeNull()
    // The capability must not linger in history, the address bar, or a
    // bookmark someone makes of this page.
    expect(window.location.hash).toBe('')
  })

  it('lets a fresh login replace whoever was signed in before', async () => {
    sessionStorage.setItem('korestra.session', 'old-session')
    history.replaceState(null, '', '/#session=' + 'b'.repeat(64))
    const session = await bootstrapSession()
    expect(session).toBe('b'.repeat(64))
    expect(getStoredSession()).toBe('b'.repeat(64))
    expect(localStorage.getItem('korestra.shared.session')).toBeNull()
  })

  it('returns null rather than inventing a session when there is nothing', async () => {
    expect(await bootstrapSession()).toBeNull()
  })

  it('ignores a fragment that is not a session or a nonce', async () => {
    history.replaceState(null, '', '/#view=review')
    expect(await bootstrapSession()).toBeNull()
    expect(window.location.hash).toBe('#view=review')
  })

  it('opening the address is enough: the page asks the server for the session', async () => {
    const fetchMock = vi.fn(async (url: string, init?: RequestInit) =>
      url === '/api/v1/session' && init?.method === 'POST'
        ? new Response(JSON.stringify({ session: 's-open', tenant_id: 't-1' }), { status: 200 })
        : new Response('{}', { status: 404 }),
    )
    vi.stubGlobal('fetch', fetchMock)
    expect(await bootstrapSession()).toBe('s-open')
    expect(getStoredSession()).toBe('s-open')
  })

  it('a session the server refuses is replaced once and the request retried', async () => {
    sessionStorage.setItem('korestra.session', 'stale')
    const seen: string[] = []
    const fetchMock = vi.fn(async (url: string, init?: RequestInit) => {
      const h = new Headers(init?.headers)
      seen.push(`${init?.method ?? 'GET'} ${url} ${h.get('x-korestra-session') ?? '-'}`)
      if (url === '/api/v1/session') return new Response(JSON.stringify({ session: 'fresh' }), { status: 200 })
      return h.get('x-korestra-session') === 'fresh'
        ? new Response('[]', { status: 200 })
        : new Response('', { status: 401 })
    })
    vi.stubGlobal('fetch', fetchMock)
    const res = await apiFetch('/api/v1/projects')
    expect(res.status).toBe(200)
    expect(getStoredSession()).toBe('fresh')
    expect(seen).toEqual(['GET /api/v1/projects stale', 'POST /api/v1/session -', 'GET /api/v1/projects fresh'])
  })

  it('shared mode has no such route: no session is invented', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('', { status: 404 })))
    expect(await bootstrapSession()).toBeNull()
  })

  it('clears a stale local session when the server refuses it and has no /session', async () => {
    sessionStorage.setItem('korestra.session', 'stale-local')
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string) =>
        url === '/api/v1/session' ? new Response('', { status: 404 }) : new Response('', { status: 401 }),
      ),
    )
    const res = await apiFetch('/api/v1/auth/me')
    expect(res.status).toBe(401)
    expect(getStoredSession()).toBeNull()
  })

  it('a new tab stays signed in from the cookie when this tab has no session', async () => {
    // A second tab, and a browser opened again, have empty sessionStorage.
    // The sign-in lives in the HttpOnly cookie; /auth/me returns the account.
    const fetchMock = vi.fn(async (url: string, init?: RequestInit) => {
      if (url === '/api/v1/auth/me') {
        expect(init?.credentials).toBe('include')
        return new Response(
          JSON.stringify({
            mode: 'shared',
            account: { email: 'ana@x.test', id: 'a1' },
          }),
          { status: 200, headers: { 'content-type': 'application/json' } },
        )
      }
      return new Response('', { status: 404 })
    })
    vi.stubGlobal('fetch', fetchMock)
    expect(await bootstrapSession()).toBe('cookie')
    expect(sessionStorage.getItem('korestra.signed-in')).toBe('1')
    expect(fetchMock.mock.calls.map((c) => c[0])).toEqual(['/api/v1/auth/me'])
  })
})
