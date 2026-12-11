// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { fireEvent, render, screen, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { SignInScreen } from './Account'

// The first start of a team server: nobody has an account, so the sign-in
// page is the setup screen — the setup code, the organization's name and
// the administrator's account. Then the first project is set up.

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } })
}

function wrap(ui: React.ReactNode) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(<QueryClientProvider client={client}>{ui}</QueryClientProvider>)
}

const field = (label: string, value: string) =>
  fireEvent.change(screen.getByLabelText(label), { target: { value } })

describe('the setup screen', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.clear()
    window.history.replaceState(null, '', '/')
  })

  it('makes the administrator with the setup code, then goes to the project', async () => {
    const posts: Array<{ url: string; body: unknown }> = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input)
        if (url.endsWith('/api/v1/auth/config'))
          return json({ mode: 'shared', self_signup: false, min_password_chars: 10, setup_required: true })
        if (url.endsWith('/api/v1/auth/setup')) {
          posts.push({ url, body: JSON.parse(String(init?.body)) })
          return json({ session: 'cookie', account: { platform_admin: true } }, 201)
        }
        return json({}, 404)
      }),
    )
    const done = vi.fn()
    wrap(<SignInScreen onSignedIn={done} />)
    await waitFor(() => expect(screen.getByTestId('setup')).toBeTruthy())
    expect(screen.queryByTestId('sign-in')).toBeNull()
    field('Setup code', 'ABCD-1234-EF56')
    field('Organization name', 'Acme')
    field('Your name', 'Owner')
    field('Email', 'owner@example.com')
    field('Password', 'correct horse battery staple')
    fireEvent.click(screen.getByTestId('setup-submit'))
    await waitFor(() => expect(done).toHaveBeenCalled())
    expect(posts[0].body).toEqual({
      setup_code: 'ABCD-1234-EF56',
      email: 'owner@example.com',
      password: 'correct horse battery staple',
      name: 'Owner',
      org_name: 'Acme',
    })
    // The first project is next.
    expect(window.location.pathname).toBe('/projects')
  })

  it('says why a wrong code is refused, and signs in once there is an account', async () => {
    let setUp = false
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input)
        if (url.endsWith('/api/v1/auth/config'))
          return json({ mode: 'shared', self_signup: false, min_password_chars: 10, setup_required: setUp })
        if (url.endsWith('/api/v1/auth/setup'))
          return json({ error: 'wrong_setup_code', detail: 'that is not the setup code' }, 403)
        return json({}, 404)
      }),
    )
    const first = wrap(<SignInScreen onSignedIn={() => {}} />)
    await waitFor(() => expect(screen.getByTestId('sign-in')).toBeTruthy())
    first.unmount()
    setUp = true
    wrap(<SignInScreen onSignedIn={() => {}} />)
    await waitFor(() => expect(screen.getByTestId('setup')).toBeTruthy())
    field('Setup code', 'WRONG')
    field('Email', 'owner@example.com')
    field('Password', 'correct horse battery staple')
    fireEvent.click(screen.getByTestId('setup-submit'))
    await waitFor(() => expect(screen.getByTestId('setup-error').textContent).toContain('not the setup code'))
  })
})
