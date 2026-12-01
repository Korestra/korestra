// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi } from 'vitest'
import { render, screen } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { ProjectPart } from './Projects'
import { apiFetch } from './session'
// The installation's one project, after the mocks.
import './one-project'

vi.mock('./session', () => ({ apiFetch: vi.fn() }))

// Shared-mode e2e: an organization admin with no role in a
// project now gets its content refused — the page showed that as scattered
// errors ("Could not load uploads", "forbidden"). It says it once.
describe('a project you have no role in', () => {
  it('says so once and shows none of its content', async () => {
    sessionStorage.setItem('korestra.review.project', 'p1')
    window.history.replaceState(null, '', '/projects?project=p1')
    // What the server says an organization admin without a project role may do.
    const access = {
      role: null,
      read: false,
      review: false,
      propose: false,
      manage: false,
      sources: true,
      members: true,
      org_admin: true,
    }
    const row = { id: 'p1', name: 'Ledger', slug: 'ledger', description: 'd', lifecycle: 'active', links: [], access }
    vi.mocked(apiFetch).mockImplementation(async (url: string) => {
      const path = url.split('?')[0]
      if (path === '/api/v1/project') return new Response(JSON.stringify(row), { status: 200 })
      if (path === '/api/v1/projects/p1') return new Response(JSON.stringify(row), { status: 200 })
      return new Response(
        JSON.stringify({ action: 'read_content', error: 'forbidden', reason: 'NoProjectRole' }),
        { status: 403 },
      )
    })
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    render(
      <QueryClientProvider client={client}>
        <ProjectPart part="about" />
      </QueryClientProvider>,
    )
    expect((await screen.findByTestId('no-project-role')).textContent).toMatch(/no role in this project/i)
    expect(screen.queryByText('Uploads')).toBeNull()
    expect(screen.queryByRole('tab', { name: 'Coverage' })).toBeNull()
  })
})
