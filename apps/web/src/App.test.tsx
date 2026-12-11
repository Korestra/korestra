// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { render, screen, waitFor, fireEvent } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { App, sharedViews } from './App'
import { FULL_ACCESS } from './ProjectPicker'
import { PRODUCT } from './product'
// The installation's one project, after the mocks.
import './one-project'

function renderApp() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  return render(
    <QueryClientProvider client={client}>
      <App />
    </QueryClientProvider>,
  )
}

function okHealth() {
  vi.stubGlobal(
    'fetch',
    vi.fn(async (url: string) => {
      if (String(url).includes('/api/v1/health/dependencies'))
        return new Response(
          JSON.stringify({
            status: 'ok',
            application: 'korestra',
            dependencies: {
              project_store: { status: 'ok', kind: 'memory', detail: 'roundtrip ok' },
              evidence_store: { status: 'degraded', kind: 'filesystem', detail: 'not yet created' },
              keychain: { status: 'ok', kind: 'os-keychain', detail: 'reachable' },
            },
          }),
          { status: 200, headers: { 'content-type': 'application/json' } },
        )
      if (String(url).startsWith('/api/')) return new Response('[]', { status: 404 })
      return new Response(
        JSON.stringify({
          status: 'ok',
          application: 'korestra',
          tenant_id: 't-123',
          note: 'process-level health only; dependency health reported separately',
        }),
        { status: 200, headers: { 'content-type': 'application/json' } },
      )
    }),
  )
}

describe('App shell', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.clear()
    window.history.replaceState(null, '', '/')
  })

  it('renders healthy local service state, without internals', async () => {
    sessionStorage.setItem('korestra.session', 's-1')
    okHealth()
    renderApp()
    await waitFor(() => expect(screen.getByText(`${PRODUCT}`)).toBeTruthy())
    expect(screen.getByTestId('service-pill').textContent).toContain(`${PRODUCT} is running`)
    // The tenant id and the probe's status code are not for people.
    expect(screen.queryByText('t-123')).toBeNull()
    expect(screen.queryByTestId('tenant-pill')).toBeNull()
  })

  it('shows an honest error state when the local service is down', async () => {
    // negative case: UI must not fake a healthy state on network failure
    sessionStorage.setItem('korestra.session', 's-1')
    vi.stubGlobal('fetch', vi.fn(async () => { throw new Error('ECONNREFUSED') }))
    renderApp()
    await waitFor(() => expect(screen.getByRole('alert')).toBeTruthy())
    expect(screen.getByText('Local service unavailable')).toBeTruthy()
  })

  it('shows an honest session error when there is no valid launch link', async () => {
    // negative case: consumed/missing nonce must NOT fake a session or show data
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => new Response('{"error":"forbidden"}', { status: 403 })),
    )
    renderApp()
    await waitFor(() =>
      expect(screen.getByText('Session could not be established')).toBeTruthy(),
    )
    expect(screen.queryByText(`${PRODUCT}`)).toBeNull()
  })

  it('offers the sign-in page in SHARED mode, and only there', async () => {
    // Without sign-in there is no login at any
    // point; shared mode must have one, because there is a person to
    // identify. The UI decides from the service's reported mode, never by
    // guessing from a 401.
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input)
        if (url.includes('/healthz'))
          return new Response(JSON.stringify({ status: 'ok', application: 'korestra', mode: 'shared' }), {
            status: 200,
          })
        if (url.includes('/api/v1/auth/config'))
          return new Response(
            JSON.stringify({ mode: 'shared', self_signup: true, min_password_chars: 10 }),
            { status: 200 },
          )
        return new Response('{"error":"unauthenticated"}', { status: 401 })
      }),
    )
    renderApp()
    await waitFor(() => expect(screen.getByTestId('sign-in')).toBeTruthy())
    expect(screen.getByText(`Sign in to ${PRODUCT}`)).toBeTruthy()
    expect(screen.getByLabelText('Email')).toBeTruthy()
    // Sign-up is offered only because this server allows it.
    await waitFor(() => expect(screen.getByTestId('go-signup')).toBeTruthy())
    // It must NOT show local mode's "launch link expired" story here.
    expect(screen.queryByText('Session could not be established')).toBeNull()
  })

  it('signs in with a password and opens the organization', async () => {
    localStorage.clear()
    const calls: Array<{ url: string; body?: string }> = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input)
        calls.push({ url, body: init?.body as string | undefined })
        if (url.includes('/healthz'))
          return new Response(JSON.stringify({ status: 'ok', application: 'korestra', mode: 'shared' }), {
            status: 200,
          })
        if (url.includes('/api/v1/auth/config'))
          return new Response(
            JSON.stringify({ mode: 'shared', organizations: 'single', self_signup: false, min_password_chars: 10 }),
            { status: 200 },
          )
        if (url.includes('/api/v1/auth/login'))
          return new Response(JSON.stringify({ session: 's-shared' }), { status: 200 })
        if (url.includes('/api/v1/auth/me')) {
          const signedIn = new Headers(init?.headers).get('x-korestra-session') === 's-shared'
          if (!signedIn) return new Response('{}', { status: 401 })
          return new Response(
            JSON.stringify({
              mode: 'shared',
              organizations: 'single',
              account: { id: 'a1', email: 'ana@x.test', display_name: 'Ana', platform_admin: false, has_password: true },
              orgs: [{ id: 'o1', name: 'Acme', slug: 'acme', role: 'owner', suspended: false }],
              current_org: { id: 'o1', name: 'Acme', slug: 'acme', suspended: false },
              role: 'owner',
              principal_id: 'p1',
            }),
            { status: 200 },
          )
        }
        return new Response('[]', { status: 200 })
      }),
    )
    renderApp()
    await waitFor(() => expect(screen.getByTestId('sign-in')).toBeTruthy())
    expect(screen.queryByTestId('go-signup')).toBeNull()
    fireEvent.change(screen.getByLabelText('Email'), { target: { value: 'ana@x.test' } })
    fireEvent.change(screen.getByLabelText('Password'), { target: { value: 'a long password' } })
    fireEvent.click(screen.getByTestId('sign-in-submit'))
    await waitFor(() => expect(screen.getByTestId('shared-shell')).toBeTruthy())
    expect(screen.getAllByText('Acme').length).toBeGreaterThan(0)
    expect(screen.getByRole('link', { name: 'Organization' })).toBeTruthy()
    // Not the Korestra administrator: no Administration.
    expect(screen.queryByText('Administration')).toBeNull()
    const login = calls.find((c) => c.url.includes('/api/v1/auth/login'))
    expect(JSON.parse(login!.body!)).toEqual({ email: 'ana@x.test', password: 'a long password' })
    expect(localStorage.getItem('korestra.shared.session')).toBeNull()
  })

  // Shared-mode UX pass:
  // grouped menu, Brief is home, the install's pages and
  // a one-organization switcher are not shown.

  // Shared-mode e2e: the bookmarklet's /clip page showed the
  // Overview in shared mode — the shared layout rendered only its menu pages.
  it('opens the clip page in shared mode and clips the address', async () => {
    localStorage.setItem('korestra.shared.session', 's-shared')
    window.history.replaceState(null, '', '/clip?url=https%3A%2F%2Fexample.org%2Fdoc&project=p-1')
    const posted: string[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input)
        if (url.includes('/healthz'))
          return new Response(JSON.stringify({ status: 'ok', application: 'korestra', mode: 'shared' }), { status: 200 })
        if (url.includes('/api/v1/auth/me'))
          return new Response(
            JSON.stringify({
              mode: 'shared',
              organizations: 'single',
              account: { id: 'a1', email: 'ana@x.test', display_name: 'Ana', platform_admin: false, has_password: true },
              orgs: [{ id: 'o1', name: 'Acme', slug: 'acme', role: 'owner', suspended: false }],
              current_org: { id: 'o1', name: 'Acme', slug: 'acme', suspended: false },
              role: 'owner',
              principal_id: 'p1',
            }),
            { status: 200 },
          )
        if (url.includes('/clip') && init?.method === 'POST') {
          posted.push(url + ' ' + String(init.body))
          return new Response(JSON.stringify({ already: false }), { status: 200 })
        }
        if (url.endsWith('/api/v1/project'))
          return new Response(JSON.stringify({ id: 'p-1', name: 'One', slug: 'one', lifecycle: 'active' }), {
            status: 200,
          })
        if (url.includes('/api/v1/auth/config'))
          return new Response(JSON.stringify({ mode: 'shared', organizations: 'single', self_signup: false }), {
            status: 200,
          })
        return new Response('{}', { status: 200 })
      }),
    )
    renderApp()
    await waitFor(() => expect(screen.getByTestId('shared-shell')).toBeTruthy())
    await waitFor(() => expect(screen.getByRole('heading', { name: 'Clip a page' })).toBeTruthy())
    await waitFor(() => expect(posted.length).toBe(1))
    expect(posted[0]).toContain('/api/v1/projects/p-1/clip')
    expect(posted[0]).toContain('https://example.org/doc')
  })

  it('never renders a login or sign-up prompt', async () => {
    // invariant: local UX has no login screen
    sessionStorage.setItem('korestra.session', 's-1')
    okHealth()
    renderApp()
    await waitFor(() => expect(screen.getByText(`${PRODUCT}`)).toBeTruthy())
    const html = document.body.innerHTML.toLowerCase()
    expect(html).not.toContain('login')
    expect(html).not.toContain('sign up')
    expect(html).not.toContain('password')
  })

  it('guarded probe shows 404-not-401 when session is attached', async () => {
    sessionStorage.setItem('korestra.session', 's-1')
    okHealth()
    renderApp()
    await waitFor(() => expect(screen.getByTestId('service-pill').dataset.session).toBe('404'))
    // Attached, not refused: the page does not say the session expired.
    expect(screen.getByTestId('service-pill').textContent).not.toContain('expired')
  })

  it('renders honest per-dependency health, never faking ok', async () => {
    sessionStorage.setItem('korestra.session', 's-1')
    window.history.replaceState(null, '', '/computer')
    okHealth()
    renderApp()
    await waitFor(() => expect(screen.getByTestId('deps-panel')).toBeTruthy())
    expect(screen.getByTestId('dep-project_store').textContent).toContain('ok')
    expect(screen.getByTestId('dep-evidence_store').textContent).toContain('degraded')
  })

  it('opens the page an older address names', async () => {
    sessionStorage.setItem('korestra.session', 's-1')
    okHealth()
    window.history.replaceState(null, '', '/review?project=p-9')
    renderApp()
    await waitFor(() => expect(screen.getByRole('region', { name: 'Inbox' })).toBeTruthy())
    // The address becomes the new page's, the project kept.
    expect(window.location.pathname).toBe('/inbox')
    expect(window.location.search).toContain('project=p-9')
  })

  it('shows an explicit unreachable state when the dependency probe fails', async () => {
    // negative case: failed probe must render "unreachable", never "ok"
    sessionStorage.setItem('korestra.session', 's-1')
    window.history.replaceState(null, '', '/computer')
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string) => {
        if (String(url).includes('/api/v1/health/dependencies'))
          return new Response('oops', { status: 500 })
        return new Response(
          JSON.stringify({ status: 'ok', application: 'korestra', tenant_id: 't-1', note: '' }),
          { status: 200, headers: { 'content-type': 'application/json' } },
        )
      }),
    )
    renderApp()
    await waitFor(() => expect(screen.getByTestId('deps-unreachable')).toBeTruthy())
  })

  it('re-bootstraps when a fresh launch link is pasted into an open tab', async () => {
    // Server restarted: old session is stale (401), user pastes the new
    // #bootstrap=... URL -> hashchange (no reload) must exchange the nonce.
    sessionStorage.setItem('korestra.session', 'stale-session')
    let bootstrapCalls = 0
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string, init?: RequestInit) => {
        if (String(url).includes('/api/v1/bootstrap')) {
          bootstrapCalls += 1
          expect(JSON.parse(String(init?.body)).nonce).toBe('fresh-nonce')
          return new Response(
            JSON.stringify({ session: 'fresh-session', tenant_id: 't-2' }),
            { status: 200, headers: { 'content-type': 'application/json' } },
          )
        }
        if (String(url).includes('/api/v1/health/dependencies'))
          return new Response(
            JSON.stringify({
              status: 'ok',
              application: 'korestra',
              dependencies: {
                project_store: { status: 'ok', kind: 'memory', detail: 'ok' },
                evidence_store: { status: 'ok', kind: 'filesystem', detail: 'ok' },
                keychain: { status: 'ok', kind: 'os-keychain', detail: 'ok' },
              },
            }),
            { status: 200, headers: { 'content-type': 'application/json' } },
          )
        if (String(url).startsWith('/api/')) {
          // Guarded probe: stale session -> 401, fresh one -> 200.
          const auth = new Headers(init?.headers).get('x-korestra-session')
          return new Response('[]', { status: auth === 'fresh-session' ? 200 : 401 })
        }
        return new Response(
          JSON.stringify({ status: 'ok', application: 'korestra', tenant_id: 't-2', note: '' }),
          { status: 200, headers: { 'content-type': 'application/json' } },
        )
      }),
    )
    renderApp()
    // Initial mount: stale session is used (no nonce yet) -> probe 401.
    await waitFor(() => expect(screen.getByTestId('service-pill').dataset.session).toBe('401'))
    expect(screen.getByTestId('service-pill').textContent).toContain('Session expired')
    // Paste a fresh launch link: same-document hashchange only.
    window.location.hash = '#bootstrap=fresh-nonce'
    await waitFor(() => expect(bootstrapCalls).toBe(1))
    await waitFor(() => expect(screen.getByTestId('service-pill').dataset.session).toBe('200'))
    // Fragment cleared after exchange; new session stored.
    expect(window.location.hash).not.toContain('bootstrap=')
    expect(sessionStorage.getItem('korestra.session')).toBe('fresh-session')
  })
})

// The menu is what the person may use.
describe('the shared menu by role', () => {
  const none = { ...FULL_ACCESS, read: false, review: false, propose: false, manage: false, sources: false, members: false, org_admin: false }
  const sorted = (s: Set<string>) => [...s].sort()
  it('gives a reader their work, not the project\'s configuration or decisions', () => {
    // Settings holds only what is their own.
    expect(sorted(sharedViews({ ...none, role: 'reader', read: true }, false))).toEqual(
      ['account', 'agents', 'ask', 'home', 'memory', 'projects', 'settings', 'usage'],
    )
  })
  it('gives a reviewer the Inbox', () => {
    expect(sharedViews({ ...none, role: 'reviewer', read: true, review: true, propose: true }, false).has('inbox')).toBe(true)
  })
  it('gives a project admin the project pages, and nothing of the organization', () => {
    const views = sharedViews({ ...FULL_ACCESS, role: 'project_admin', org_admin: false }, false)
    for (const v of ['home', 'inbox', 'memory', 'sources', 'agents', 'activity', 'settings']) expect(views.has(v as never)).toBe(true)
    expect(views.has('organization')).toBe(false)
  })
  it('gives an organization admin without a role only what they administer', () => {
    expect(sorted(sharedViews({ ...none, sources: true, members: true, org_admin: true }, true))).toEqual(
      ['account', 'organization', 'projects', 'settings', 'usage'],
    )
  })
  it('gives a person with no project their usage and account', () => {
    expect(sorted(sharedViews(null, false))).toEqual(['account', 'projects', 'usage'])
  })
})
