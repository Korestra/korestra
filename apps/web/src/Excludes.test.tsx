// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import Excludes from './Excludes'
// The installation's one project, after the mocks.
import './one-project'

// Places a project's
// agents never read — added by link or id, removed, saved as a whole list;
// members only see it.

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } })
}

function wrap(ui: React.ReactNode) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(<QueryClientProvider client={client}>{ui}</QueryClientProvider>)
}

const stored = {
  excludes: [
    { url: 'slack:C0HRTEAM1', provider: 'slack', container: 'C0HRTEAM1', kind: 'slack_channel', label: 'Slack conversation C0HRTEAM1' },
    { url: 'acme/secret', provider: 'github', container: 'acme/secret', kind: 'repository', label: 'GitHub repository acme/secret' },
  ],
  can_manage: true,
}

describe('excluded places', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
  })

  it('a project admin adds and removes places; the whole list is saved', async () => {
    const puts: Array<{ excludes: string[] }> = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
        if (init?.method === 'PUT') {
          const body = JSON.parse(String(init.body)) as { excludes: string[] }
          puts.push(body)
          if (body.excludes.some((e) => e.includes('filter='))) {
            return json({ error: 'invalid_excludes', detail: 'a Jira filter is a search, not a place' }, 422)
          }
          return json({
            excludes: body.excludes.map((url) => ({ url, provider: 'x', container: url, kind: 'k', label: url })),
            can_manage: true,
          })
        }
        return json(stored)
      }),
    )
    wrap(<Excludes project="p1" />)
    const rows = await screen.findAllByTestId('exclude-row')
    expect(rows.map((r) => r.textContent)).toEqual([
      expect.stringContaining('Slack conversation C0HRTEAM1'),
      expect.stringContaining('GitHub repository acme/secret'),
    ])
    fireEvent.click(within(rows[1]).getByRole('button', { name: /Remove/ }))
    fireEvent.change(screen.getByLabelText('Links or ids to exclude'), {
      target: { value: 'https://acme.atlassian.net/browse/PAY-7\nhttps://acme.atlassian.net/issues/?filter=1' },
    })
    fireEvent.click(screen.getByRole('button', { name: 'Add' }))
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(screen.getByRole('alert').textContent).toContain('a Jira filter is a search'))
    expect(puts[0].excludes).toEqual([
      'slack:C0HRTEAM1',
      'https://acme.atlassian.net/browse/PAY-7',
      'https://acme.atlassian.net/issues/?filter=1',
    ])
    // Fixed and saved.
    const filterRow = screen.getAllByTestId('exclude-row').find((r) => r.textContent?.includes('filter=1'))!
    fireEvent.click(within(filterRow).getByRole('button', { name: /Remove/ }))
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(screen.getByText('Saved.')).toBeTruthy())
    expect(puts[1].excludes).toEqual(['slack:C0HRTEAM1', 'https://acme.atlassian.net/browse/PAY-7'])
  })

  it('says what saving withdraws from memory, and accepts web addresses and MCP servers', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
        if (init?.method === 'PUT') {
          return json({
            excludes: [
              { url: 'https://intranet.example.org/hr/', provider: 'web', container: 'intranet.example.org', kind: 'web_page', label: 'Web pages under intranet.example.org/hr' },
              { url: 'mcp:wiki', provider: 'mcp', container: 'wiki', kind: 'mcp_server', label: 'MCP server wiki' },
            ],
            can_manage: true,
            withdrawn: [{ claim_id: 'c1', statement: 'Leave needs two weeks notice.' }],
          })
        }
        return json({ excludes: [], can_manage: true })
      }),
    )
    wrap(<Excludes project="p1" />)
    const section = await screen.findByTestId('excludes')
    expect(section.textContent).toContain('withdrawn from memory')
    expect(section.textContent).toContain('mcp:')
    expect(section.textContent).toContain("models' own web search")
    fireEvent.change(screen.getByLabelText('Links or ids to exclude'), {
      target: { value: 'https://intranet.example.org/hr/ mcp:wiki' },
    })
    fireEvent.click(screen.getByRole('button', { name: 'Add' }))
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    const note = await screen.findByTestId('excludes-withdrawn')
    expect(note.textContent).toContain('1 statement')
    expect(note.textContent).toContain('Leave needs two weeks notice.')
  })

  it('a member sees the list but cannot change it', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => json({ ...stored, can_manage: false })),
    )
    wrap(<Excludes project="p1" />)
    expect((await screen.findAllByTestId('exclude-row')).length).toBe(2)
    expect(screen.queryByRole('button', { name: 'Save' })).toBeNull()
    expect(screen.queryByLabelText('Links or ids to exclude')).toBeNull()
    expect(screen.getByText(/Only a project admin/)).toBeTruthy()
  })
})
