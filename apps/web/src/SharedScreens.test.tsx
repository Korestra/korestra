// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { SettingsForm } from './ProjectSettings'
import { InviteForm } from './OrgAdmin'
import { withProject } from './session'
// The installation's one project, after the mocks.
import './one-project'

// A project's settings are its project admin's, secrets are never sent
// back, and invitations are links to pass on.

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } })
}

function wrap(ui: React.ReactNode) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(<QueryClientProvider client={client}>{ui}</QueryClientProvider>)
}

const setting = (over: Record<string, unknown>) => ({
  name: 'LLM_MODEL',
  scope: 'project',
  secret: false,
  kind: { type: 'text' },
  group: 'Model',
  label: 'Model',
  help: 'The model.',
  set: false,
  value: null,
  ...over,
})

describe('project settings', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.clear()
  })

  it('sends only what changed, keeps a secret it does not show, and removes one on purpose', async () => {
    const puts: unknown[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
        if (init?.method === 'PUT') {
          puts.push(JSON.parse(String(init.body)))
          return json({ changed: [] })
        }
        return json({
          project_id: 'p1',
          source: 'project',
          editable: true,
          settings: [
            setting({ name: 'LLM_MODEL', value: 'old-model', set: true }),
            setting({ name: 'LLM_API_KEY', secret: true, label: 'API key', value: '••••••••', set: true }),
            setting({ name: 'KORESTRA_AUTO_APPROVE', label: 'Publish', kind: { type: 'switch' }, group: 'Agent and chat' }),
          ],
        })
      }),
    )
    wrap(<SettingsForm project="p1" />)
    await waitFor(() => expect(screen.getByTestId('project-settings')).toBeTruthy())
    // The mask is never put in a field as if it were the value.
    const key = within(screen.getByTestId('setting-LLM_API_KEY')).getByLabelText('API key') as HTMLInputElement
    expect(key.value).toBe('')
    expect(key.type).toBe('password')
    // A browser must never fill a saved Korestra password into a secret.
    expect(key.getAttribute('autocomplete')).toBe('new-password')
    // The model is picked; a model the list does not show is typed in the picker.
    fireEvent.click(within(screen.getByTestId('setting-LLM_MODEL')).getByRole('button', { name: 'Model' }))
    fireEvent.change(screen.getByLabelText('Search models'), { target: { value: 'new-model' } })
    fireEvent.keyDown(screen.getByLabelText('Search models'), { key: 'Enter' })
    fireEvent.change(within(screen.getByTestId('setting-KORESTRA_AUTO_APPROVE')).getByLabelText('Publish'), {
      target: { value: 'off' },
    })
    fireEvent.click(screen.getByTestId('save-settings'))
    await waitFor(() => expect(puts).toHaveLength(1))
    expect(puts[0]).toEqual({ settings: { LLM_MODEL: 'new-model', KORESTRA_AUTO_APPROVE: 'off' } })

    // Removing the secret is a click, not an emptied field.
    await waitFor(() => expect(screen.getByTestId('save-settings')).toBeTruthy())
    fireEvent.click(within(screen.getByTestId('setting-LLM_API_KEY')).getByText('Remove'))
    fireEvent.click(screen.getByTestId('save-settings'))
    await waitFor(() => expect(puts).toHaveLength(2))
    expect(puts[1]).toEqual({ settings: { LLM_API_KEY: null } })
  })

  it('local mode sets a project\'s own values; what it does not set is unset, never .env', async () => {
    const puts: unknown[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (_: RequestInfo | URL, init?: RequestInit) => {
        if (init?.method === 'PUT') {
          puts.push(JSON.parse(String(init.body)))
          return json({ changed: [] })
        }
        return json({
          project_id: 'p1',
          source: 'local_project',
          editable: true,
          settings: [
            setting({ value: 'alpha-model', set: true }),
            setting({ name: 'LLM_CHAT_MODEL', label: 'Chat model' }),
          ],
        })
      }),
    )
    wrap(<SettingsForm project="p1" />)
    await waitFor(() => expect(screen.getByTestId('project-settings')).toBeTruthy())
    expect(screen.getByText(/Which connectors this project uses is on the Connectors tab/)).toBeTruthy()
    expect(screen.getByTestId('project-settings').textContent).not.toContain('.env')
    const chat = within(screen.getByTestId('setting-LLM_CHAT_MODEL')).getByRole('button', { name: 'Chat model' })
    // Nothing set: the chat uses the model above.
    expect(chat.textContent).toContain('Same as the model above')
    expect((chat as HTMLButtonElement).disabled).toBe(false)
    fireEvent.click(chat)
    fireEvent.change(screen.getByLabelText('Search models'), { target: { value: 'alpha-chat' } })
    fireEvent.keyDown(screen.getByLabelText('Search models'), { key: 'Enter' })
    // Removing the model is its own choice in the picker.
    fireEvent.click(within(screen.getByTestId('setting-LLM_MODEL')).getByRole('button', { name: 'Model' }))
    fireEvent.mouseDown(screen.getByRole('option', { name: /Not set/ }))
    fireEvent.click(screen.getByTestId('save-settings'))
    await waitFor(() => expect(puts).toHaveLength(1))
    expect(puts[0]).toEqual({ settings: { LLM_CHAT_MODEL: 'alpha-chat', LLM_MODEL: null } })
  })

  it('names the project for routes that belong to one', () => {
    sessionStorage.setItem('korestra.review.project', 'p-42')
    expect(withProject('/api/v1/models')).toBe('/api/v1/models?project=p-42')
    expect(withProject('/api/v1/mcp-servers/x/test')).toBe('/api/v1/mcp-servers/x/test?project=p-42')
    expect(withProject('/api/v1/tools?project=p-1')).toBe('/api/v1/tools?project=p-1')
    expect(withProject('/api/v1/projects')).toBe('/api/v1/projects')
  })
})

describe('organizations and accounts', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.clear()
  })

  it('an invitation is a link to pass on', async () => {
    const posts: unknown[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (_: RequestInfo | URL, init?: RequestInit) => {
        posts.push(JSON.parse(String(init?.body)))
        return json({ invite_url: 'https://korestra.example/#invite=tok123', role: 'member' }, 201)
      }),
    )
    wrap(<InviteForm endpoint="/api/v1/org/invites" mayInviteOwner={false} projects={[{ id: 'p1', name: 'Apollo' }]} />)
    // An admin cannot make owners.
    expect(screen.queryByRole('option', { name: 'Owner' })).toBeNull()
    fireEvent.change(screen.getByLabelText('Email (optional)'), { target: { value: 'bo@x.test' } })
    fireEvent.change(screen.getByLabelText('Project'), { target: { value: 'p1' } })
    fireEvent.change(screen.getByLabelText('Project role'), { target: { value: 'reviewer' } })
    fireEvent.click(screen.getByText('Create invitation'))
    await waitFor(() => expect(screen.getByTestId('copy-link')).toBeTruthy())
    expect((screen.getByLabelText('Invitation link') as HTMLInputElement).value).toBe(
      'https://korestra.example/#invite=tok123',
    )
    expect(posts[0]).toEqual({ email: 'bo@x.test', role: 'member', project_id: 'p1', project_role: 'reviewer' })
  })
})
