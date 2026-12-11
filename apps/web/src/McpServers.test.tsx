// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { fireEvent, render, screen, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import McpServers from './McpServers'
// The installation's one project, after the mocks.
import './one-project'

const STATE = {
  hidden: '••••••••',
  config: {
    mcpServers: {
      fake: { command: 'python3', args: ['server.py'], env: { FAKE_KEY: '••••••••' } },
      remote: { url: 'https://mcp.example.com/mcp', disabled: true },
    },
  },
  servers: [
    {
      name: 'fake',
      kind: 'stdio',
      disabled: false,
      status: 'connected',
      error: null,
      checked_at: '2026-09-28T10:00:00Z',
      tools: [
        { name: 'echo', description: 'Say it back.', read_only: true },
        { name: 'add_note', description: 'Add a note.', read_only: false },
      ],
    },
    { name: 'remote', kind: 'http', disabled: true, status: 'disabled', error: null, checked_at: null, tools: [] },
  ],
}

function renderIt() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(
    <QueryClientProvider client={client}>
      <McpServers />
    </QueryClientProvider>,
  )
}

describe('MCP servers', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.setItem('korestra.session', 's-1')
  })

  it('shows the configuration with secrets hidden, each server and the tools that may change things', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify(STATE))))
    renderIt()
    const box = (await screen.findByTestId('mcp-config')) as HTMLTextAreaElement
    await waitFor(() => expect(box.value).toContain('"FAKE_KEY": "••••••••"'))
    expect(screen.getByTestId('mcp-status-fake').textContent).toContain('connected')
    expect(screen.getByTestId('mcp-status-remote').textContent).toContain('disabled')
    expect(screen.getByTestId('mcp-tools-fake').textContent).toContain('2 tools — 1 may change things')
    expect(screen.getByTestId('mcp-warning').textContent).toContain('They act for real')
  })

  it('saves the JSON as written and says when it is not JSON', async () => {
    const calls: Array<{ url: string; init?: RequestInit }> = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string, init?: RequestInit) => {
        calls.push({ url, init })
        return new Response(JSON.stringify(STATE))
      }),
    )
    renderIt()
    const box = (await screen.findByTestId('mcp-config')) as HTMLTextAreaElement
    await waitFor(() => expect(box.value).toContain('fake'))
    fireEvent.change(box, { target: { value: '{ not json' } })
    fireEvent.click(screen.getByTestId('mcp-save'))
    expect((await screen.findByTestId('mcp-save-error')).textContent).toContain('Not valid JSON')
    fireEvent.change(box, { target: { value: '{"mcpServers": {"deepwiki": {"url": "https://mcp.deepwiki.com/mcp"}}}' } })
    fireEvent.click(screen.getByTestId('mcp-save'))
    await waitFor(() => expect(calls.some((c) => c.init?.method === 'PUT')).toBe(true))
    const put = calls.find((c) => c.init?.method === 'PUT')!
    expect(put.url).toBe('/api/v1/mcp-servers')
    expect(JSON.parse(put.init!.body as string)).toEqual({
      mcpServers: { deepwiki: { url: 'https://mcp.deepwiki.com/mcp' } },
    })
  })

  it('tests one server and shows why it failed', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string) => {
        if (url.endsWith('/test')) {
          return new Response(JSON.stringify({ ok: false, error: 'could not start korestra-x: No such file' }))
        }
        return new Response(JSON.stringify(STATE))
      }),
    )
    renderIt()
    fireEvent.click(await screen.findByTestId('mcp-test-fake'))
    expect((await screen.findByTestId('mcp-error-fake')).textContent).toContain('could not start korestra-x')
  })

  it('toggles always-allow for a specific tool or all operations from a server', async () => {
    let current = structuredClone(STATE)
    const puts: Array<{ url: string; body: unknown }> = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string, init?: RequestInit) => {
        if (init?.method === 'PUT' && url.endsWith('/always-allow')) {
          const body = JSON.parse(init.body as string) as { all: boolean; tools: string[] }
          puts.push({ url, body })
          current = {
            ...current,
            config: {
              mcpServers: {
                ...current.config.mcpServers,
                fake: {
                  ...current.config.mcpServers.fake,
                  ...(body.all ? { alwaysAllow: true } : body.tools.length ? { alwaysAllow: body.tools } : {}),
                },
              },
            },
            servers: current.servers.map((s) =>
              s.name === 'fake'
                ? { ...s, always_allow_all: body.all, always_allow_tools: body.all ? [] : body.tools }
                : s,
            ),
          }
          return new Response(JSON.stringify(current))
        }
        return new Response(JSON.stringify(current))
      }),
    )
    renderIt()
    const toolCheck = (await screen.findByTestId('mcp-always-allow-tool-fake-add_note')) as HTMLInputElement
    expect(toolCheck.checked).toBe(false)
    fireEvent.click(toolCheck)
    await waitFor(() =>
      expect(puts[0]).toEqual({
        url: '/api/v1/mcp-servers/fake/always-allow',
        body: { all: false, tools: ['add_note'] },
      }),
    )
    expect((await screen.findByTestId('mcp-always-allow-badge-fake')).textContent).toContain('1 always allowed')

    const allCheck = screen.getByTestId('mcp-always-allow-all-fake') as HTMLInputElement
    fireEvent.click(allCheck)
    await waitFor(() =>
      expect(puts[1]).toEqual({
        url: '/api/v1/mcp-servers/fake/always-allow',
        body: { all: true, tools: [] },
      }),
    )
    expect((await screen.findByTestId('mcp-always-allow-badge-fake')).textContent).toContain('always allow all')
  })
})
