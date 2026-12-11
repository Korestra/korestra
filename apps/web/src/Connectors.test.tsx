// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import Connectors, { ProjectConnectors, callbackUrl, loginLine } from './Connectors'
// The installation's one project, after the mocks.
import './one-project'

function wrap(ui: React.ReactElement) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(<QueryClientProvider client={client}>{ui}</QueryClientProvider>)
}

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } })
}

const signIn = (platform: string, available: boolean) => ({
  platform,
  available,
  app_from: available ? 'owner' : null,
  scopes: ['read:jira-work'],
  register_at: 'developer console',
  docs: 'https://example.test/docs',
  callback_path: `/api/v1/connectors/${platform}/oauth/callback`,
})

const LOCAL = {
  mode: 'local',
  connectors: [
    {
      id: 'github',
      name: 'GitHub',
      about: 'Repositories',
      private: '',
      token_help: 'Read-only.',
      login: { connected: true, how: 'token', account: null },
      fields: [{ name: 'GITHUB_TOKEN', label: 'GitHub token', help: 'read', secret: true, holders: 'both', set: false, value: null }],
      sign_in: signIn('github', true),
      missing: [],
    },
    {
      id: 'atlassian',
      name: 'Atlassian (Jira and Confluence)',
      about: 'Work items and pages',
      private: '',
      token_help: 'Its account reads.',
      login: { connected: true, how: 'oauth', account: 'acme', site: 'https://acme.atlassian.net' },
      fields: [],
      sign_in: signIn('atlassian', false),
      missing: [],
    },
    {
      id: 'google_drive',
      name: 'Google Drive',
      about: 'Folders and files',
      private: '',
      token_help: 'No personal tokens.',
      login: { connected: false, how: null, account: null },
      fields: [],
      sign_in: signIn('google', true),
      missing: [],
    },
  ],
  apps: [
    { platform: 'slack', name: 'Slack', client_id: null, secret_set: false, in_use_from: null, callback_path: '/api/v1/connectors/slack/oauth/callback' },
    { platform: 'google', name: 'Google', client_id: 'g-id', secret_set: true, in_use_from: 'owner', callback_path: '/api/v1/connectors/google/oauth/callback' },
  ],
}

describe('Connectors', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.setItem('korestra.session', 's-1')
  })

  it('says how each connector is logged in, never offers an MCP or built-in choice, and signs in with the platform', async () => {
    const calls: Array<{ url: string; body: unknown }> = []
    const opened = vi.fn()
    vi.stubGlobal('open', opened)
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input)
        if (init?.method === 'POST' && url.includes('/oauth/start')) {
          calls.push({ url, body: JSON.parse(String(init.body)) })
          return json({ authorize_url: 'https://accounts.google.com/o/oauth2/v2/auth?x=1' })
        }
        if (init?.method === 'PUT') {
          calls.push({ url, body: JSON.parse(String(init.body)) })
          return json({})
        }
        if (url.endsWith('/api/v1/connectors')) return json(LOCAL)
        return json({ servers: {} })
      }),
    )
    wrap(<Connectors />)
    await waitFor(() => expect(screen.getByTestId('connector-github')).toBeTruthy())
    expect(screen.getByTestId('connector-state-github').textContent).toContain('Connected with a token')
    expect(screen.getByTestId('connector-github').textContent).not.toContain('.env')
    expect(screen.getByTestId('connector-state-atlassian').textContent).toContain(
      'Signed in as acme · https://acme.atlassian.net',
    )
    expect(screen.queryByText(/official/i)).toBeNull()
    expect(screen.queryByText(/built-in/i)).toBeNull()
    // No sign-in app: no button that cannot work; the token form is the way.
    expect(screen.queryByTestId('connector-sign-in-atlassian')).toBeNull()
    expect(screen.getByTestId('connector-no-app-atlassian').textContent).toContain('Your OAuth apps')

    fireEvent.click(screen.getByTestId('connector-sign-in-google_drive'))
    await waitFor(() => expect(opened).toHaveBeenCalled())
    expect(calls[0]).toEqual({
      url: '/api/v1/connectors/google_drive/oauth/start',
      body: { origin: window.location.origin },
    })

    const apps = screen.getByTestId('oauth-apps')
    expect(within(apps).getAllByText(/oauth\/callback/, { selector: 'code' })).toHaveLength(2)
    const google = screen.getByTestId('oauth-app-google')
    fireEvent.change(within(google).getByLabelText('Google client secret'), { target: { value: 'g-secret' } })
    expect(within(google).getByLabelText('Google client secret').getAttribute('autocomplete')).toBe('new-password')
    fireEvent.click(within(google).getByText('Save'))
    await waitFor(() => expect(calls).toHaveLength(2))
    expect(calls[1]).toEqual({ url: '/api/v1/connectors/apps/google', body: { client_secret: 'g-secret' } })
  })

  it('names the callback a platform returns to', () => {
    expect(callbackUrl('/api/v1/connectors/google/oauth/callback', 'google')).toBe(
      `${window.location.origin}/api/v1/connectors/google/oauth/callback`,
    )
    expect(loginLine({ connected: false, how: null, account: null })).toBe('Not connected')
    expect(loginLine({ connected: true, how: 'service_account', account: 'korestra@x.iam' })).toBe(
      'Connected with a service account as korestra@x.iam',
    )
  })

  it('in local mode a project only turns connectors on; the install login is on the Connectors page', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () =>
        json({
          mode: 'local',
          editable: true,
          connectors: [
            {
              id: 'slack',
              name: 'Slack',
              about: 'Channels',
              private: 'direct messages and group DMs',
              token_help: '',
              enabled: true,
              login: { connected: true, how: 'bot', account: null },
            },
          ],
        }),
      ),
    )
    wrap(<ProjectConnectors project="p1" />)
    const slack = await screen.findByTestId('project-connector-slack')
    expect(slack.textContent).toContain('The install’s login: Connected with a bot token')
    expect(within(slack).queryByText('Use a token instead')).toBeNull()
  })
})
