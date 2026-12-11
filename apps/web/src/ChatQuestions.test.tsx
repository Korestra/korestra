// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { render, screen, fireEvent, waitFor, within } from '@testing-library/react'
import AskPanel from './Ask'
import { apiFetch } from './session'

// The chat asks with fixed options and "Something else".

vi.mock('./session', () => ({ apiFetch: vi.fn() }))
vi.mock('./ProjectPicker', () => ({
  default: () => null,
  selectedProject: () => sessionStorage.getItem('korestra.review.project'),
  useSelectedProject: () => sessionStorage.getItem('korestra.review.project'),
}))

const mocked = vi.mocked(apiFetch)
const json = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status })
const at = new Date().toISOString()

function answered(text: string, extra: Record<string, unknown> = {}) {
  return {
    mode: 'model',
    model: 'm',
    abstained: false,
    sections: [{ text, citations: [] }],
    uncertainty: [],
    followup_questions: [],
    notes: [],
    read_claims: 0,
    read_sources: 0,
    ...extra,
  }
}

const question = {
  id: 'q1',
  question: 'Which environment?',
  options: [{ label: 'Staging', description: 'pre-release' }, { label: 'Production' }],
}

type Calls = Array<{ method: string; path: string; body: unknown }>

function serve(view: Record<string, unknown>, extra?: (path: string, method: string, body: unknown) => Response | null) {
  const calls: Calls = []
  mocked.mockImplementation(async (path: string, init?: RequestInit) => {
    const method = init?.method ?? 'GET'
    const body = typeof init?.body === 'string' ? JSON.parse(init.body) : null
    calls.push({ method, path, body })
    const hit = extra?.(path, method, body)
    if (hit) return hit
    if (path === '/api/v1/models') return json({ configured: false, models: [] })
    if (path === '/api/v1/projects/p1/chats') return json({ sessions: [{ ...view, messages: 2 }] })
    if (path === `/api/v1/projects/p1/chats/${view.id}`) return json(view)
    if (path.endsWith('/messages') && method === 'POST') return json({ started: true }, 202)
    if (path.includes('/questions/') && method === 'POST') return json({ answered: true })
    return json({})
  })
  return calls
}

function chat(messages: unknown[], extra: Record<string, unknown> = {}) {
  return {
    id: 's1',
    title: 'Health',
    created_at: at,
    updated_at: at,
    pending: messages.some((m) => (m as { status: string }).status === 'pending'),
    messages,
    trigger: 'chat',
    read_only: false,
    ...extra,
  }
}

const userMsg = (seq: number, text: string, extra: Record<string, unknown> = {}) => ({
  seq,
  role: 'user',
  status: 'complete',
  text,
  reply: null,
  created_at: at,
  ...extra,
})

describe('chat questions', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    mocked.mockReset()
    sessionStorage.clear()
    sessionStorage.setItem('korestra.review.project', 'p1')
    sessionStorage.setItem('korestra.chat.active.p1', 's1')
  })

  it('a waiting question offers its options and Something else, and posts the answer', async () => {
    const calls = serve(
      chat(
        [
          userMsg(1, 'Is it healthy?'),
          { seq: 2, role: 'assistant', status: 'pending', text: '', reply: { question }, created_at: at },
        ],
        { follow_live: false },
      ),
    )
    render(<AskPanel pollMs={60_000} />)
    const card = await screen.findByTestId('chat-question')
    expect(card.textContent).toContain('Which environment?')
    expect(within(card).getByRole('button', { name: /Something else/ })).toBeTruthy()
    fireEvent.click(within(card).getByRole('button', { name: /Staging/ }))
    await waitFor(() =>
      expect(calls).toContainEqual({
        method: 'POST',
        path: '/api/v1/projects/p1/chats/s1/questions/q1',
        body: { chose: ['Staging'] },
      }),
    )
  })

  it('Something else sends the person’s own words', async () => {
    const calls = serve(
      chat([
        userMsg(1, 'Is it healthy?'),
        { seq: 2, role: 'assistant', status: 'pending', text: '', reply: { question }, created_at: at },
      ]),
    )
    render(<AskPanel pollMs={60_000} />)
    const card = await screen.findByTestId('chat-question')
    fireEvent.click(within(card).getByRole('button', { name: /Something else/ }))
    fireEvent.change(within(card).getByLabelText('Your own answer'), { target: { value: 'the EU replica' } })
    fireEvent.click(within(card).getByRole('button', { name: 'Send answer' }))
    await waitFor(() =>
      expect(calls).toContainEqual({
        method: 'POST',
        path: '/api/v1/projects/p1/chats/s1/questions/q1',
        body: { chose: [], other: 'the EU replica' },
      }),
    )
  })

  it('an unanswered question on the last reply is answered by the next message; answered ones say what', async () => {
    const calls = serve(
      chat([
        userMsg(1, 'What shipped?'),
        {
          seq: 2,
          role: 'assistant',
          status: 'complete',
          text: 'x',
          reply: answered('Which release?', {
            questions: [
              { ...question, id: 'q0', question: 'Which team?', answer: { chose: ['Staging'] } },
              { id: 'q2', question: 'Which release?', options: [{ label: '4.2' }, { label: '4.3' }], answer: null },
            ],
          }),
          created_at: at,
        },
      ]),
    )
    render(<AskPanel pollMs={60_000} />)
    expect((await screen.findByTestId('answered-question')).textContent).toContain('you answered Staging')
    const card = await screen.findByTestId('chat-question')
    fireEvent.click(within(card).getByRole('button', { name: '4.3' }))
    await waitFor(() =>
      expect(calls.find((c) => c.path === '/api/v1/projects/p1/chats/s1/messages')?.body).toMatchObject({
        message: '4.3',
      }),
    )
  })
})
