// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { fireEvent, render, screen, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import Agents from './Agents'

// Project admins define agents (variables, a secret never shown back);
// members run them — a run is a chat bound to the agent.

vi.mock('./ProjectPicker', () => ({
  default: () => null,
  selectedProject: () => sessionStorage.getItem('korestra.review.project'),
  useSelectedProject: () => sessionStorage.getItem('korestra.review.project'),
}))

const HIDDEN = '••••••••'

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } })
}

function wrap(ui: React.ReactNode) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(<QueryClientProvider client={client}>{ui}</QueryClientProvider>)
}

const deploy = {
  id: 'a1',
  name: 'Deploy checker',
  description: 'Says whether staging is healthy',
  instructions: 'Check staging.',
  tags: ['default'],
  commands: true,
  allowed_commands: ['kubectl get'],
  max_calls: 40,
  model: null,
  effort: null,
  variables: [
    { name: 'DEPLOY_HOST', secret: false, set: true, value: 'staging.example' },
    { name: 'KUBE_TOKEN', secret: true, set: true, value: HIDDEN },
  ],
  servers: [],
  mcp_servers: { mcpServers: {} },
  missing: [],
  ready: true,
  origin_chat: null,
  runs: 0,
  schedules: 0,
}

describe('agents', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.clear()
    sessionStorage.setItem('korestra.review.project', 'p1')
  })

  it('a project admin edits an agent and a stored secret is kept, not sent again', async () => {
    const sent: Array<[string, string, unknown]> = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input)
        const method = init?.method ?? 'GET'
        if (method !== 'GET') sent.push([method, url, init?.body ? JSON.parse(String(init.body)) : null])
        if (url === '/api/v1/projects/p1/agents/a1' && method === 'PUT') return json(deploy)
        if (url.endsWith('/agents')) return json({ agents: [deploy], can_manage: true, mode: 'local', hidden: HIDDEN })
        if (url.endsWith('/runs')) return json({ sessions: [] })
        if (url.endsWith('/models')) return json({ configured: false, models: [] })
        return json({})
      }),
    )
    wrap(<Agents />)
    fireEvent.click(await screen.findByTestId('agent-Deploy checker'))
    fireEvent.click(await screen.findByTestId('agent-tab-definition'))
    const editor = await screen.findByTestId('agent-editor')
    expect(editor.textContent).not.toContain('hunter')
    fireEvent.change(screen.getByLabelText('Instructions'), { target: { value: 'Check staging and prod.' } })
    fireEvent.click(screen.getByTestId('save-agent'))
    await waitFor(() => expect(sent.length).toBe(1))
    const [method, url, body] = sent[0] as [string, string, { instructions: string; variables: unknown[] }]
    expect(method).toBe('PUT')
    expect(url).toBe('/api/v1/projects/p1/agents/a1')
    expect(body.instructions).toBe('Check staging and prod.')
    expect(body.variables).toEqual([
      { name: 'DEPLOY_HOST', secret: false, inherit: true, file: false, optional: false, value: 'staging.example' },
      { name: 'KUBE_TOKEN', secret: true, inherit: true, file: false, optional: false, value: HIDDEN },
    ])
  })

  // Who manages an agent (project admin, the
  // organization's owner or admin) shows an admin value — a secret too — on
  // purpose; a file variable is a text box kept exactly.
  it('who manages an agent shows a stored secret, and a file variable is a text box kept exactly', async () => {
    const sent: Array<[string, string, unknown]> = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input)
        const method = init?.method ?? 'GET'
        if (method !== 'GET') sent.push([method, url, init?.body ? JSON.parse(String(init.body)) : null])
        if (url.endsWith('/agents/a1/reveal'))
          return json({ name: 'KUBE_TOKEN', secret: true, file: false, set: true, value: 'tok-REVEALED' })
        if (url === '/api/v1/projects/p1/agents/a1' && method === 'PUT') return json(deploy)
        if (url.endsWith('/agents')) return json({ agents: [deploy], can_manage: true, mode: 'shared', hidden: HIDDEN })
        if (url.endsWith('/runs')) return json({ sessions: [] })
        if (url.endsWith('/models')) return json({ configured: false, models: [] })
        return json({})
      }),
    )
    wrap(<Agents />)
    fireEvent.click(await screen.findByTestId('agent-Deploy checker'))
    fireEvent.click(await screen.findByTestId('agent-tab-definition'))
    await screen.findByTestId('agent-editor')
    const token = screen.getByLabelText('Value of KUBE_TOKEN') as HTMLInputElement
    expect(token.value).toBe(HIDDEN)
    fireEvent.click(screen.getByRole('button', { name: 'Show KUBE_TOKEN' }))
    await waitFor(() => expect(token.value).toBe('tok-REVEALED'))
    expect(token.type).toBe('text')
    expect(sent).toContainEqual(['POST', '/api/v1/projects/p1/agents/a1/reveal', { name: 'KUBE_TOKEN' }])
    fireEvent.click(screen.getByRole('button', { name: 'Hide KUBE_TOKEN' }))
    expect(token.value).toBe(HIDDEN)

    fireEvent.click(screen.getByRole('button', { name: 'Add variable' }))
    const names = screen.getAllByLabelText('Variable name')
    fireEvent.change(names[names.length - 1], { target: { value: 'KUBECONFIG' } })
    fireEvent.click(screen.getByLabelText('KUBECONFIG is a file'))
    fireEvent.click(screen.getByLabelText('KUBECONFIG is optional'))
    const box = screen.getByLabelText('Value of KUBECONFIG')
    expect(box.tagName).toBe('TEXTAREA')
    const kube = 'apiVersion: v1\nclusters:\n  - name: prod\n\n'
    fireEvent.change(box, { target: { value: kube } })
    fireEvent.click(screen.getByTestId('save-agent'))
    await waitFor(() => expect(sent.some(([m]) => m === 'PUT')).toBe(true))
    const body = sent.find(([m]) => m === 'PUT')![2] as { variables: Array<Record<string, unknown>> }
    expect(body.variables[2]).toEqual({
      name: 'KUBECONFIG',
      secret: true,
      inherit: true,
      file: true,
      optional: true,
      value: kube,
    })
  })

  it('a member runs an agent: no editing, and the run starts under the agent', async () => {
    const posted: string[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input)
        if (init?.method === 'POST') {
          posted.push(url)
          return json(
            {
              session: {
                id: 's1',
                title: 'Is staging healthy?',
                created_at: '2026-10-07T10:00:00Z',
                updated_at: '2026-10-07T10:00:00Z',
                pending: false,
                messages: 2,
                agent_id: 'a1',
                trigger: 'manual',
              },
            },
            202,
          )
        }
        if (url.endsWith('/agents'))
          return json({
            agents: [{ ...deploy, variables: deploy.variables.map(({ value: _v, ...v }) => v) }],
            can_manage: false,
            mode: 'shared',
            hidden: HIDDEN,
          })
        if (url.endsWith('/runs')) return json({ sessions: [] })
        if (url.endsWith('/chats/s1'))
          return json({
            id: 's1',
            title: 'Is staging healthy?',
            created_at: '2026-10-07T10:00:00Z',
            updated_at: '2026-10-07T10:00:00Z',
            pending: false,
            messages: [],
            agent_id: 'a1',
            trigger: 'manual',
            read_only: false,
          })
        if (url.endsWith('/models')) return json({ configured: false, models: [] })
        return json({})
      }),
    )
    wrap(<Agents />)
    expect(screen.queryByTestId('new-agent')).toBeNull()
    fireEvent.click(await screen.findByTestId('agent-Deploy checker'))
    expect((await screen.findByTestId('agent-hello')).textContent).toContain('What should Deploy checker do?')
    fireEvent.click(screen.getByTestId('agent-tab-definition'))
    expect((await screen.findByTestId('agent-readonly')).textContent).toContain('KUBE_TOKEN (secret)')
    fireEvent.click(screen.getByTestId('agent-tab-runs'))
    await screen.findByTestId('agent-runs')
    const box = document.querySelector('form.composer textarea') as HTMLTextAreaElement
    fireEvent.change(box, { target: { value: 'Is staging healthy?' } })
    fireEvent.submit(box.closest('form') as HTMLFormElement)
    await waitFor(() => expect(posted).toContain('/api/v1/projects/p1/agents/a1/runs'))
  })
})
