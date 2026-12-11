// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { fireEvent, render, screen, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import Variables from './Variables'
import AskPanel from './Ask'

// Project variables (a secret never shown back, kept when saved untouched);
// a chat's command waits for Run / Deny.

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

const stored = {
  variables: [
    { name: 'REGION', secret: false, set: true, value: 'eu-1' },
    { name: 'KUBE_TOKEN', secret: true, set: true, value: HIDDEN },
  ],
  can_manage: true,
  hidden: HIDDEN,
}

describe('project variables', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.clear()
    sessionStorage.setItem('korestra.review.project', 'p1')
  })

  it('a project admin adds one; the stored secret goes back as the hidden marker', async () => {
    const puts: unknown[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        if (init?.method === 'PUT') {
          puts.push(JSON.parse(String(init.body)))
          return json(stored)
        }
        expect(String(input)).toBe('/api/v1/variables?project=p1')
        return json(stored)
      }),
    )
    wrap(<Variables project="p1" shared={false} />)
    expect((await screen.findAllByTestId('project-variable')).length).toBe(2)
    fireEvent.click(screen.getByText('Add variable'))
    const names = screen.getAllByLabelText('Variable name')
    fireEvent.change(names[2], { target: { value: 'LOG_LEVEL' } })
    fireEvent.change(screen.getByLabelText('Value of LOG_LEVEL'), { target: { value: 'debug' } })
    fireEvent.click(screen.getByTestId('save-variables'))
    await waitFor(() => expect(puts.length).toBe(1))
    expect(puts[0]).toEqual({
      variables: [
        { name: 'REGION', secret: false, value: 'eu-1' },
        { name: 'KUBE_TOKEN', secret: true, value: HIDDEN },
        { name: 'LOG_LEVEL', secret: true, value: 'debug' },
      ],
    })
  })

  // Saving an emptied value removes the value; a value
  // without a name is said, not silently dropped as "Saved.".
  it('an emptied secret is removed on save, and a nameless value is refused', async () => {
    const puts: unknown[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (_: RequestInfo | URL, init?: RequestInit) => {
        if (init?.method === 'PUT') {
          puts.push(JSON.parse(String(init.body)))
          return json(stored)
        }
        return json(stored)
      }),
    )
    wrap(<Variables project="p1" shared={false} />)
    await screen.findAllByTestId('project-variable')
    expect((screen.getByTestId('save-variables') as HTMLButtonElement).disabled, 'nothing changed').toBe(true)
    const secret = screen.getByLabelText('Value of KUBE_TOKEN') as HTMLInputElement
    // A browser must never fill a saved Korestra password into a secret.
    expect(secret.getAttribute('autocomplete')).toBe('new-password')
    fireEvent.focus(secret)
    fireEvent.blur(secret)
    expect(secret.placeholder).toBe('value removed on save')
    fireEvent.click(screen.getByText('Add variable'))
    fireEvent.change(screen.getAllByLabelText('Value of variable')[0], { target: { value: 'orphan' } })
    fireEvent.click(screen.getByTestId('save-variables'))
    expect(await screen.findByRole('alert')).toBeTruthy()
    expect(puts).toHaveLength(0)
    fireEvent.click(screen.getByRole('button', { name: 'Remove variable' }))
    fireEvent.click(screen.getByTestId('save-variables'))
    await waitFor(() => expect(puts.length).toBe(1))
    expect(puts[0]).toEqual({
      variables: [
        { name: 'REGION', secret: false, value: 'eu-1' },
        { name: 'KUBE_TOKEN', secret: true, value: '' },
      ],
    })
  })

  it('a member sees the names only', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () =>
        json({
          variables: [
            { name: 'REGION', secret: false, set: true },
            { name: 'KUBE_TOKEN', secret: true, set: true },
          ],
          can_manage: false,
          hidden: HIDDEN,
        }),
      ),
    )
    wrap(<Variables project="p1" shared />)
    expect((await screen.findByTestId('variable-names')).textContent).toBe('REGION, KUBE_TOKEN (secret)')
    expect(screen.queryByTestId('save-variables')).toBeNull()
  })
})

describe('a chat command waits for the person', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.clear()
    sessionStorage.setItem('korestra.review.project', 'p1')
  })

  function pending(readOnly: boolean) {
    return {
      id: 's1',
      title: 'Check staging',
      created_at: '2026-10-07T10:00:00Z',
      updated_at: '2026-10-07T10:00:00Z',
      pending: true,
      read_only: readOnly,
      trigger: 'chat',
      messages: [
        { seq: 1, role: 'user', status: 'complete', text: 'Is staging up?', reply: null, created_at: '2026-10-07T10:00:00Z' },
        {
          seq: 2,
          role: 'assistant',
          status: 'pending',
          text: '',
          created_at: '2026-10-07T10:00:00Z',
          reply: {
            status: 'Waiting for you to allow a command…',
            progress: [],
            approval: { id: 'a1', command: 'kubectl get pods -n staging', place: 'lab-box' },
          },
        },
      ],
    }
  }

  it('Run allows it', async () => {
    const posted: Array<[string, unknown]> = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input)
        if (init?.method === 'POST') {
          posted.push([url, JSON.parse(String(init.body))])
          return json({ answered: true, run: true })
        }
        if (url.endsWith('/chats')) return json({ sessions: [{ ...pending(false), messages: 2 }] })
        if (url.endsWith('/chats/s1')) return json(pending(false))
        if (url.endsWith('/models')) return json({ configured: false, models: [] })
        return new Response('', { status: 404 })
      }),
    )
    sessionStorage.setItem('korestra.chat.active.p1', 's1')
    render(<AskPanel pollMs={60_000} />)
    const card = await screen.findByTestId('command-approval')
    expect(card.textContent).toContain('kubectl get pods -n staging')
    expect(card.textContent).toContain('lab-box')
    fireEvent.click(screen.getByTestId('approve-command'))
    await waitFor(() =>
      expect(posted).toContainEqual(['/api/v1/projects/p1/chats/s1/approvals/a1', { run: true }]),
    )
  })

  it('a shared viewer sees the question but cannot answer it', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input)
        if (url.endsWith('/agents/ag/runs'))
          return json({ sessions: [{ ...pending(true), messages: 2, shared_by: 'p2', shared_by_name: 'Rita' }] })
        if (url.endsWith('/chats/s1')) return json(pending(true))
        if (url.endsWith('/models')) return json({ configured: false, models: [] })
        return new Response('', { status: 404 })
      }),
    )
    sessionStorage.setItem('korestra.chat.active.p1.ag', 's1')
    render(<AskPanel pollMs={60_000} agent={{ id: 'ag', name: 'Checker', team: true }} />)
    expect((await screen.findByText(/Waiting for its owner to allow a command/)).textContent).toContain(
      'kubectl get pods',
    )
    expect(screen.queryByTestId('approve-command')).toBeNull()
  })
})
