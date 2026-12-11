// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { render, screen, waitFor, fireEvent } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { ProjectPart } from './Projects'
import type { Project } from './types'
// The installation's one project, after the mocks.
import './one-project'

// Lifecycle / export UI.
//
// What these tests pin:
// - Archive uses the dedicated lifecycle endpoint and reports the
//   SERVER-confirmed consequence. The old generic settings PATCH did not stop
//   collection, so a UI that only flips `archived` would be lying.
// - Deletion requires explicit confirmation in the UI and clears the shared
//   selection key, so Ask/Review cannot keep pointing at a deleted project.
// - No developer artefacts (export preview, manifest, internal ids) are shown.

/** Settings → General and Settings → Archive or delete, for the selected project. */
function renderProjects() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  return render(
    <QueryClientProvider client={client}>
      <ProjectPart part="about" />
      <ProjectPart part="lifecycle" />
    </QueryClientProvider>,
  )
}

const baseProject: Project = {
  tenant_id: 't-1',
  id: 'life-uuid-1',
  name: 'Lifecycle Project',
  slug: 'lifecycle-project',
  local_path: '/home/user/projects/lifecycle',
  archived: false,
  settings_version: 1,
  created_at: '2026-09-18T00:00:00Z',
  updated_at: '2026-09-18T00:00:00Z',
}

/** Route the calls the lifecycle UI makes; record what it hit. */
function stubApi(overrides: {
  project?: Project
  onArchive?: (body: unknown) => Response
  onDelete?: (body: unknown) => Response
  onPreview?: (body: unknown) => Response
  calls?: string[]
}) {
  const proj = overrides.project ?? baseProject
  vi.stubGlobal(
    'fetch',
    vi.fn(async (url: string, init?: RequestInit) => {
      const u = String(url)
      const method = init?.method ?? 'GET'
      overrides.calls?.push(`${method} ${u}`)
      const body = init?.body ? JSON.parse(init.body as string) : undefined

      if (u === `/api/v1/projects/${proj.id}/archive` && method === 'POST') {
        return (
          overrides.onArchive?.(body) ??
          new Response(
            JSON.stringify({
              lifecycle: 'archived',
              collection_stopped: true,
              note: 'source schedules disabled and queued collection jobs will not run',
            }),
            { status: 200, headers: { 'content-type': 'application/json' } },
          )
        )
      }
      if (u === `/api/v1/projects/${proj.id}/unarchive` && method === 'POST') {
        return new Response(
          JSON.stringify({ lifecycle: 'active', collection_resumed: true }),
          { status: 200, headers: { 'content-type': 'application/json' } },
        )
      }
      if (u === `/api/v1/projects/${proj.id}` && method === 'DELETE') {
        return (
          overrides.onDelete?.(body) ??
          new Response(
            JSON.stringify({
              lifecycle: 'deleted',
              invalidated: {
                schedules_disabled: 1,
                jobs_cancelled: 2,
                projections_dropped: 5,
                claims_suppressed: 7,
              },
              evidence_retained: true,
            }),
            { status: 200, headers: { 'content-type': 'application/json' } },
          )
        )
      }
      if (u === `/api/v1/projects/${proj.id}/exports/preview` && method === 'POST') {
        return (
          overrides.onPreview?.(body) ??
          new Response(
            JSON.stringify({
              refused: false,
              audience: 'owner',
              lifecycle: 'active',
              included_count: 12,
              excluded_count: 3,
              contents: 'approved current claims with their citations',
              note: 'preview only — nothing has been exported or sent anywhere',
            }),
            { status: 200, headers: { 'content-type': 'application/json' } },
          )
        )
      }
      if (u === `/api/v1/projects/${proj.id}` && method === 'GET') {
        return new Response(JSON.stringify(proj), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        })
      }
      if (u === `/api/v1/projects/${proj.id}/components`) {
        return new Response('[]', {
          status: 200,
          headers: { 'content-type': 'application/json' },
        })
      }
      if (u === `/api/v1/projects/${proj.id}/manifest`) {
        return new Response(JSON.stringify({ manifest_version: '1.0' }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        })
      }
      if (u === '/api/v1/project') {
        return new Response(JSON.stringify(proj), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        })
      }
      return new Response('Not found', { status: 404 })
    }),
  )
}

async function selectProject() {
  // The project selected at the top of the menu.
  if (!sessionStorage.getItem('korestra.review.project')) sessionStorage.setItem('korestra.review.project', baseProject.id)
  renderProjects()
  await waitFor(() => expect(screen.getAllByTestId('project-details').length).toBe(2))
}

/** Archive or delete is its own part of Settings: nothing to open. */
function openLifecycle() {}

describe('project lifecycle UI', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.clear()
    sessionStorage.setItem('korestra.session', 'test-session')
    window.history.replaceState(null, '', '/projects')
  })

  it('archives via the lifecycle endpoint and reports what the server stopped', async () => {
    const calls: string[] = []
    stubApi({ calls })
    await selectProject()
    openLifecycle()

    fireEvent.click(screen.getByTestId('archive-toggle-button'))

    // The dedicated lifecycle route must be used — not the settings PATCH,
    // which cannot stop collection.
    await waitFor(() =>
      expect(calls).toContain('POST /api/v1/projects/life-uuid-1/archive'),
    )
    expect(
      calls.some((c) => c === 'PATCH /api/v1/projects/life-uuid-1'),
    ).toBe(false)

    // The server-confirmed consequence is shown to the operator.
    await waitFor(() => expect(screen.getByTestId('lifecycle-status')).toBeTruthy())
    expect(screen.getByTestId('lifecycle-status').textContent).toMatch(/archived/i)
    expect(screen.getByTestId('lifecycle-status').textContent).toMatch(
      /collection|jobs|schedule/i,
    )
  })

  it('requires typed confirmation to delete and clears the shared selection', async () => {
    const calls: string[] = []
    stubApi({
      calls,
      onDelete: (body) => {
        const b = body as { confirm_slug?: string }
        if (b?.confirm_slug !== 'lifecycle-project') {
          return new Response(
            JSON.stringify({ error: 'confirmation_mismatch' }),
            { status: 400, headers: { 'content-type': 'application/json' } },
          )
        }
        return new Response(
          JSON.stringify({
            lifecycle: 'deleted',
            invalidated: { claims_suppressed: 7 },
            evidence_retained: true,
          }),
          { status: 200, headers: { 'content-type': 'application/json' } },
        )
      },
    })
    await selectProject()
    expect(sessionStorage.getItem('korestra.review.project')).toBe('life-uuid-1')
    openLifecycle()

    // Opening the delete flow must not delete anything by itself.
    fireEvent.click(screen.getByTestId('delete-project-button'))
    await waitFor(() => expect(screen.getByTestId('delete-confirm-input')).toBeTruthy())
    expect(calls.some((c) => c.startsWith('DELETE'))).toBe(false)

    // A wrong slug must keep the confirm action disabled (client-side guard)
    // or be refused by the server — either way, nothing is deleted.
    fireEvent.change(screen.getByTestId('delete-confirm-input'), {
      target: { value: 'wrong' },
    })
    fireEvent.click(screen.getByTestId('delete-confirm-button'))
    expect(
      calls.filter((c) => c.startsWith('DELETE')).length,
    ).toBeLessThanOrEqual(1)

    // The exact slug confirms.
    fireEvent.change(screen.getByTestId('delete-confirm-input'), {
      target: { value: 'lifecycle-project' },
    })
    fireEvent.click(screen.getByTestId('delete-confirm-button'))

    await waitFor(() =>
      expect(calls).toContain('DELETE /api/v1/projects/life-uuid-1'),
    )
    // A deleted project must not remain the shared selection: Ask/Review
    // read this key and would otherwise query deleted content.
    await waitFor(() =>
      expect(sessionStorage.getItem('korestra.review.project')).toBe(null),
    )
  })

  // Developer artefacts — the export preview, the raw
  // manifest, internal ids and the data-folder path — are not on the page.
  it('shows no developer artefacts', async () => {
    stubApi({})
    await selectProject()
    const page = document.body.textContent ?? ''
    expect(screen.queryByTestId('export-preview-button')).toBeNull()
    expect(screen.queryByTestId('toggle-manifest-button')).toBeNull()
    expect(page).not.toContain('life-uuid-1')
    expect(page).not.toContain('/home/user/projects/lifecycle')
    expect(page).not.toMatch(/Settings version|Stable ID|Manifest/)
    expect(screen.queryByTestId('edit-slug-input')).toBeNull()
  })

  // Found in a browser pass: a DELETED project was rendered as
  // "Archived" with an "Unarchive project" button. The server refused the
  // unarchive, but the screen told the operator deletion was reversible.
  // The server now reports the ledger state; the UI must show it.
})
