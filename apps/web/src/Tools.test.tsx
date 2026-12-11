// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import Tools from './Tools'
import { PRODUCT } from './product'
// The installation's one project, after the mocks.
import './one-project'

// Every tool of every connector and MCP server is listed and can be switched
// on or off; only tools that are on are sent to the model.

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } })
}

function wrap(ui: React.ReactNode) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(<QueryClientProvider client={client}>{ui}</QueryClientProvider>)
}

const tool = (over: Record<string, unknown>) => ({
  name: 'github_search_code',
  group: 'github',
  summary: 'Find the files whose text contains some words.',
  how: 'Searches the code of the project’s repositories for words and returns the PATHS of matching files.',
  params: [{ name: 'query', example: '"words"', required: true, about: 'words that appear in the file' }],
  switchable: true,
  read_only: true,
  used_by: ['chat', 'agent'],
  enabled: true,
  ...over,
})

function body(switches: Record<string, boolean>) {
  const on = (name: string) => switches[name] ?? true
  return {
    groups: [
      {
        id: 'github',
        label: 'GitHub',
        kind: 'builtin',
        connected: true,
        note: '',
        tools: [
          tool({ enabled: on('github_search_code') }),
          tool({ name: 'github_read_file', summary: 'Read one file’s lines.', enabled: on('github_read_file') }),
        ],
      },
      {
        id: 'mcp:deepwiki',
        label: 'deepwiki',
        kind: 'mcp',
        connected: true,
        note: '',
        tools: [
          tool({
            name: 'mcp__deepwiki__ask_question',
            group: 'mcp:deepwiki',
            summary: 'Ask a question about a repository.',
            how: 'Ask a question about a GitHub repository.',
            read_only: false,
            enabled: on('mcp__deepwiki__ask_question'),
          }),
        ],
      },
      {
        id: 'korestra',
        label: `${PRODUCT}’s own tools`,
        kind: 'korestra',
        connected: true,
        note: '',
        tools: [tool({ name: 'search_memory', group: 'korestra', switchable: false, summary: 'Reviewed memory.' })],
      },
    ],
    on: Object.values(switches).filter((v) => !v).length ? 3 - Object.values(switches).filter((v) => !v).length : 3,
    total: 3,
  }
}

describe('Tools', () => {
  let switches: Record<string, boolean>
  let puts: Array<Record<string, boolean>>

  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.setItem('korestra.session', 's-1')
    switches = {}
    puts = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string, init?: RequestInit) => {
        if (String(url) !== '/api/v1/tools') return new Response('Not found', { status: 404 })
        if (init?.method === 'PUT') {
          const sent = JSON.parse(String(init.body)).switches as Record<string, boolean>
          puts.push(sent)
          switches = { ...switches, ...sent }
        }
        return json(body(switches))
      }),
    )
  })

  it('lists every tool by connector and MCP server, with how to use it', async () => {
    wrap(<Tools />)
    const github = await screen.findByTestId('tools-group-github')
    // Folded per connector, with how many are on.
    expect((github as HTMLDetailsElement).open).toBe(false)
    expect(github.querySelector('summary')?.textContent).toMatch(/\d+ of \d+ on/)
    expect(within(github).getByText('github_search_code')).toBeTruthy()
    expect(github.textContent).toContain('Find the files whose text contains some words.')
    fireEvent.click(within(github).getAllByText('How to use')[0])
    expect(github.textContent).toContain('returns the PATHS of matching files')
    expect(github.textContent).toContain('words that appear in the file')
    const mcp = screen.getByTestId('tools-group-mcp:deepwiki')
    expect(mcp.textContent).toContain('may change things')
    expect(screen.getByTestId('tools-count').textContent).toContain('3 of 3 on')
    // Korestra's own tools that are always on are not listed: nothing to decide.
    expect(screen.queryByTestId('tools-group-korestra')).toBeNull()
    expect(screen.queryByText('search_memory')).toBeNull()
  })

  it('turns one tool off, and a whole group on or off', async () => {
    wrap(<Tools />)
    const github = await screen.findByTestId('tools-group-github')
    fireEvent.click(within(github).getByRole('switch', { name: 'Use github_search_code' }))
    await waitFor(() => expect(puts).toEqual([{ github_search_code: false }]))
    await waitFor(() =>
      expect(
        (within(screen.getByTestId('tools-group-github')).getByRole('switch', { name: 'Use github_search_code' }) as HTMLInputElement)
          .checked,
      ).toBe(false),
    )
    fireEvent.click(within(screen.getByTestId('tools-group-github')).getByRole('button', { name: 'Turn all off' }))
    await waitFor(() => expect(puts[1]).toEqual({ github_search_code: false, github_read_file: false }))
  })

  it('filters the list by name or words', async () => {
    wrap(<Tools />)
    await screen.findByTestId('tools-group-github')
    fireEvent.change(screen.getByRole('searchbox', { name: 'Filter tools' }), { target: { value: 'deepwiki' } })
    expect(screen.queryByTestId('tools-group-github')).toBeNull()
    expect(screen.getByTestId('tools-group-mcp:deepwiki')).toBeTruthy()
  })
})
