// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { App } from './App'
import { FULL_ACCESS } from './ProjectPicker'
import { PRODUCT } from './product'

// The app on its own: one project, used by one person without sign-in or by
// a team. Nothing another package registers is loaded here.

function renderApp() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(
    <QueryClientProvider client={client}>
      <App />
    </QueryClientProvider>,
  )
}

type Answer = (url: string, init?: RequestInit) => Response | undefined

function serve(answer: Answer) {
  const calls: Array<{ url: string; method: string; body?: string }> = []
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      calls.push({ url, method: init?.method ?? 'GET', body: init?.body as string | undefined })
      const own = answer(url, init)
      if (own) return own
      if (url.includes('/healthz'))
        return new Response(JSON.stringify({ status: 'ok', application: 'korestra', mode: 'local' }), { status: 200 })
      return new Response('{}', { status: 404 })
    }),
  )
  return calls
}

const json = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status })

describe('the app alone, without sign-in', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.clear()
    localStorage.clear()
    sessionStorage.setItem('korestra.session', 's-1')
    window.history.replaceState(null, '', '/')
  })

  it('has one project to set up, and nothing for several', async () => {
    serve(() => undefined)
    renderApp()
    await waitFor(() => expect(screen.getByTestId('home-empty')).toBeTruthy())
    await waitFor(() => expect(screen.getByTestId('no-projects').textContent).toContain('No project yet'))
    // The way forward is setting the project up, not a list of projects.
    expect(screen.getByRole('link', { name: 'Set up the project' }).getAttribute('href')).toBe('/projects')
    const nav = screen.getByRole('navigation')
    expect(within(nav).getByRole('link', { name: 'Project' })).toBeTruthy()
    expect(within(nav).queryByRole('link', { name: /projects/i })).toBeNull()
    for (const page of ['Connectors', 'Usage', 'This computer'])
      expect(within(nav).getByRole('link', { name: page })).toBeTruthy()
    // No switcher, no question across projects, nothing of a team.
    expect(screen.queryByRole('combobox', { name: 'Project' })).toBeNull()
    expect(nav.textContent).not.toContain(PRODUCT + ' administrator')
  })

  it('sets the project up from a name, a description and links', async () => {
    window.history.replaceState(null, '', '/projects')
    let made = false
    const calls = serve((url, init) => {
      if (url === '/api/v1/project' && init?.method === 'PUT') {
        made = true
        return json({ id: 'p-1', name: 'Payments', slug: 'payments', description: 'Cards.', lifecycle: 'active' }, 201)
      }
      if (url === '/api/v1/project')
        return made
          ? json({ id: 'p-1', name: 'Payments', slug: 'payments', description: 'Cards.', lifecycle: 'active', links: [] })
          : json({ error: 'not_set_up' }, 404)
      return undefined
    })
    renderApp()
    await waitFor(() => expect(screen.getByTestId('project-name-input')).toBeTruthy())
    expect(screen.getByRole('heading', { name: 'Set up the project' })).toBeTruthy()
    fireEvent.change(screen.getByTestId('project-name-input'), { target: { value: 'Payments' } })
    fireEvent.change(screen.getByTestId('project-description-input'), { target: { value: 'Cards.' } })
    fireEvent.change(screen.getByTestId('project-link-input-0'), { target: { value: 'https://github.com/acme/api' } })
    fireEvent.click(screen.getByTestId('create-project-button'))
    await waitFor(() => expect(calls.some((c) => c.url === '/api/v1/project' && c.method === 'PUT')).toBe(true))
    const put = calls.find((c) => c.url === '/api/v1/project' && c.method === 'PUT')!
    expect(JSON.parse(put.body!)).toEqual({
      name: 'Payments',
      description: 'Cards.',
      links: ['https://github.com/acme/api'],
    })
    // Never the endpoint that makes another project.
    expect(calls.some((c) => c.url.startsWith('/api/v1/projects') && c.method === 'POST')).toBe(false)
    // The sidebar names the project once it exists.
    await waitFor(() => expect(screen.getByTestId('the-project').textContent).toContain('Payments'))
  })

  it("shows the project's pages for the one project", async () => {
    serve((url) => {
      if (url === '/api/v1/project')
        return json({ id: 'p-1', name: 'Payments', slug: 'payments', lifecycle: 'active', links: [] })
      return undefined
    })
    renderApp()
    await waitFor(() => expect(screen.getByTestId('the-project').textContent).toContain('Payments'))
    await waitFor(() => expect(screen.getByTestId('home')).toBeTruthy())
    expect(screen.getByRole('heading', { name: 'Payments' })).toBeTruthy()
  })
})

describe('the app alone, where people sign in', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.clear()
    localStorage.clear()
    localStorage.setItem('korestra.shared.session', 's-shared')
    window.history.replaceState(null, '', '/')
  })

  function team(platformAdmin = false) {
    return serve((url) => {
      if (url.includes('/healthz')) return json({ status: 'ok', application: 'korestra', mode: 'shared' })
      if (url.includes('/api/v1/auth/me'))
        return json({
          mode: 'shared',
          organizations: 'single',
          account: { id: 'a1', email: 'ana@x.test', display_name: 'Ana', platform_admin: platformAdmin, has_password: true },
          orgs: [{ id: 'o1', name: 'Acme', slug: 'acme', role: 'owner', suspended: false }],
          current_org: { id: 'o1', name: 'Acme', slug: 'acme', suspended: false },
          role: 'owner',
          principal_id: 'p1',
        })
      if (url === '/api/v1/project')
        return json({ id: 'p-1', name: 'Payments', slug: 'payments', lifecycle: 'active', links: [], access: FULL_ACCESS })
      return undefined
    })
  }

  it("groups the one project's pages and the organization's", async () => {
    team()
    renderApp()
    await waitFor(() => expect(screen.getByTestId('shared-shell')).toBeTruthy())
    await waitFor(() => expect(screen.getByTestId('home')).toBeTruthy())
    const nav = screen.getByRole('navigation')
    for (const page of ['Home', 'Ask', 'Inbox', 'Memory', 'Sources', 'Agents', 'Activity', 'Settings', 'Project', 'Organization', 'Usage'])
      expect(within(nav).getByRole('link', { name: page })).toBeTruthy()
    expect(screen.getByTestId('the-project').textContent).toContain('Payments')
  })

  it('keeps Account to the password, and the organization page to its people and model', async () => {
    team(true)
    window.history.replaceState(null, '', '/account')
    renderApp()
    await waitFor(() => expect(screen.getByRole('heading', { name: 'Password' })).toBeTruthy())
    expect(screen.queryByTestId('my-model')).toBeNull()
    expect(screen.queryByTestId('my-connectors-card')).toBeNull()
    // Even the server's administrator finds no further tab on Organization.
    fireEvent.click(within(screen.getByRole('navigation')).getByRole('link', { name: 'Organization' }))
    await waitFor(() => expect(screen.getByRole('heading', { name: 'Acme' })).toBeTruthy())
    expect(screen.queryByText('Administration')).toBeNull()
  })
})
