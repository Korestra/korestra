// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { render, screen, fireEvent, waitFor, within } from '@testing-library/react'
import AskPanel from './Ask'
import { apiFetch } from './session'

vi.mock('./session', () => ({
  apiFetch: vi.fn(),
}))

// The picker has its own tests; here it would consume a mocked response.
vi.mock('./ProjectPicker', () => ({
  default: () => null,
  selectedProject: () => sessionStorage.getItem('korestra.review.project'),
  useSelectedProject: () => sessionStorage.getItem('korestra.review.project'),
}))

const mockedFetch = vi.mocked(apiFetch)

const claimCitation = {
  ref_id: 'C1',
  kind: 'claim',
  claim_id: 'c-1',
  revision_id: 'r-1',
  locator: 'slack eng › 1',
  quote: 'send the JWT in a token header',
  label: 'approved memory; effective unknown',
}
const sourceCitation = {
  ref_id: 'S1',
  kind: 'source',
  claim_id: null,
  revision_id: 'r-2',
  locator: 'github acme/api › abc1234',
  quote: "expiresIn: '1h'",
  label: 'unreviewed source · github',
}

function reply(overrides: Record<string, unknown> = {}) {
  return {
    mode: 'model',
    model: 'test-model',
    abstained: false,
    sections: [{ text: 'Tokens go in a token header.', citations: [claimCitation] }],
    uncertainty: [],
    followup_questions: [],
    notes: [],
    read_claims: 1,
    read_sources: 1,
    ...overrides,
  }
}

interface FakeMessage {
  seq: number
  role: string
  kind?: string
  status: string
  text: string
  reply: unknown
  created_at: string
  attachments?: { id: string; name: string; media_type: string; kind: string; size: number; meta?: unknown }[]
}
interface FakeSession {
  id: string
  title: string
  created_at: string
  updated_at: string
  messages: FakeMessage[]
}

/** An in-memory stand-in for the chat-session API. */
function fakeServer() {
  const sessions: FakeSession[] = []
  const calls: { method: string; path: string; body: Record<string, unknown> | null }[] = []
  let n = 0
  const now = () => new Date().toISOString()
  const summary = (s: FakeSession) => ({
    id: s.id,
    title: s.title,
    created_at: s.created_at,
    updated_at: s.updated_at,
    pending: s.messages.some((m) => m.status === 'pending'),
    messages: s.messages.length,
  })
  const json = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status })
  const uploads: Record<string, { id: string; name: string; media_type: string; kind: string; size: number; meta: unknown }> = {}
  const addTurn = (s: FakeSession, text: string, files: string[] = []) => {
    const seq = s.messages.length + 1
    const attachments = files.map((f) => uploads[f]).filter(Boolean)
    s.messages.push({ seq, role: 'user', status: 'complete', text, reply: null, created_at: now(), attachments })
    s.messages.push({ seq: seq + 1, role: 'assistant', status: 'pending', text: '', reply: null, created_at: now() })
    s.updated_at = now()
  }
  const server = {
    sessions,
    calls,
    failNext: null as null | { status: number; error: string },
    seed(title: string, messages: FakeMessage[]) {
      const s = { id: `s${++n}`, title, created_at: now(), updated_at: now(), messages }
      sessions.unshift(s)
      return s
    },
    /** Finish the pending turn of a session with this reply. */
    finish(id: string, r = reply()) {
      const m = sessions.find((s) => s.id === id)!.messages.find((x) => x.status === 'pending')!
      Object.assign(m, { status: 'complete', reply: r, text: (r.sections as { text: string }[]).map((x) => x.text).join('\n\n') })
    },
    /** Finish the pending compaction of a session with this summary. */
    finishCompact(id: string, summary: string) {
      const m = sessions.find((s) => s.id === id)!.messages.find((x) => x.status === 'pending')!
      Object.assign(m, { status: 'complete', text: summary, reply: { mode: 'compact', covered: 2, notes: [] } })
    },
    uploads,
    handle: async (path: string, init?: RequestInit) => {
      const method = init?.method ?? 'GET'
      const body = typeof init?.body === 'string' ? JSON.parse(init.body) : null
      calls.push({ method, path, body })
      const up = path.match(/^\/api\/v1\/projects\/p1\/chat-attachments\?name=(.+)$/)
      if (up && method === 'POST') {
        const name = decodeURIComponent(up[1])
        if (name === 'huge.bin') return json({ error: 'file_too_large' }, 413)
        const id = `a${++n}`
        const kind = name.endsWith('.png') ? 'image' : 'text'
        const size = (init!.body as Blob).size
        uploads[id] = { id, name, media_type: kind === 'image' ? 'image/png' : 'text/plain', kind, size, meta: {} }
        return json({ attachment: uploads[id] }, 201)
      }
      if (path === '/api/v1/projects/p1/uploads/from-chat' && method === 'POST')
        return json({ receipt: { id: 'up-1', source_label: 'kept' } }, 201)
      const att = path.match(/^\/api\/v1\/projects\/p1\/chat-attachments\/([^/]+)$/)
      if (att && method === 'DELETE') return new Response(null, { status: 204 })
      if (att) return new Response('file bytes', { status: 200 })
      if (method !== 'GET' && server.failNext) {
        const f = server.failNext
        server.failNext = null
        return json({ error: f.error }, f.status)
      }
      const file = path.match(/^\/api\/v1\/projects\/p1\/chats\/([^/]+)\/files\/([^/]+)$/)
      if (file) return new Response('# Report\nbody', { status: 200 })
      const edit = path.match(/^\/api\/v1\/projects\/p1\/chat-actions\/([^/]+)$/)
      if (edit && method === 'PATCH')
        return json({ id: edit[1], status: 'proposed', summary: `Create a Jira issue: ${body?.summary}`, draft: body })
      const act = path.match(/^\/api\/v1\/projects\/p1\/chat-actions\/([^/]+)\/(apply|dismiss)$/)
      if (act && method === 'POST')
        return json({
          id: act[1],
          status: act[2] === 'apply' ? 'applied' : 'dismissed',
          result: act[2] === 'apply' ? 'project memory corrected' : '',
        })
      const stop = path.match(/^\/api\/v1\/projects\/p1\/chats\/([^/]+)\/stop$/)
      if (stop && method === 'POST') {
        const target = sessions.find((x) => x.id === stop[1])
        const pending = target?.messages.find((x) => x.status === 'pending')
        if (!pending) return json({ error: 'not_running' }, 409)
        Object.assign(pending, {
          status: 'stopped',
          reply: { mode: 'stopped', sections: [], steps: [], partial: 'Tokens are about billing…', thinking: '' },
        })
        return json({ stopped: true }, 202)
      }
      const cmp = path.match(/^\/api\/v1\/projects\/p1\/chats\/([^/]+)\/compact$/)
      if (cmp && method === 'POST') {
        const target = sessions.find((x) => x.id === cmp[1])
        if (!target) return json({ error: 'chat_not_found' }, 404)
        if (target.messages.some((x) => x.status === 'pending')) return json({ error: 'turn_in_progress' }, 409)
        if (!target.messages.some((x) => x.role === 'assistant' && x.status === 'complete' && x.kind !== 'compact'))
          return json({ error: 'nothing_to_compact', detail: 'nothing was said since the last compaction' }, 409)
        target.messages.push({
          seq: target.messages.length + 1,
          role: 'assistant',
          kind: 'compact',
          status: 'pending',
          text: '',
          reply: null,
          created_at: now(),
        })
        return json({ started: true }, 202)
      }
      const search = path.match(/^\/api\/v1\/projects\/p1\/chats\?q=(.*)$/)
      if (search && method === 'GET') {
        const words = decodeURIComponent(search[1]).toLowerCase().split(/\s+/).filter(Boolean)
        const found = sessions.filter((x) =>
          words.every(
            (w) => x.title.toLowerCase().includes(w) || x.messages.some((y) => y.text.toLowerCase().includes(w)),
          ),
        )
        return json({
          sessions: found.map((x) => {
            const hit = x.messages.find((y) => y.text.toLowerCase().includes(words[0]))
            return {
              ...summary(x),
              match: hit ? { role: hit.role, seq: hit.seq, snippet: hit.text } : { role: 'title', snippet: x.title },
            }
          }),
        })
      }
      const m = path.match(/^\/api\/v1\/projects\/p1\/chats(?:\/([^/]+))?(\/messages)?$/)
      const hist = path.match(/\/claims\/([^/]+)\/history$/)
      if (hist)
        return json([
          {
            claim_version: 1,
            subject: 'retry policy',
            predicate: 'allows',
            object_value: 'three attempts',
            review_status: 'approved',
            lifecycle: 'current',
            effective_from: null,
            known_at: '2026-06-01T00:00:00Z',
            evidence_revision_ids: ['r-1'],
          },
        ])
      if (!m) return json({ error: 'unexpected' }, 500)
      const [, id, messages] = m
      if (!id && method === 'GET') return json({ sessions: sessions.map(summary) })
      if (!id && method === 'POST') {
        const s = server.seed(String(body!.message), [])
        addTurn(s, String(body!.message), (body!.attachments as string[] | undefined) ?? [])
        return json({ session: summary(s) }, 202)
      }
      const s = sessions.find((x) => x.id === id)
      if (!s) return json({ error: 'chat_not_found' }, 404)
      if (messages) {
        if (s.messages.some((x) => x.status === 'pending')) return json({ error: 'turn_in_progress' }, 409)
        addTurn(s, String(body!.message), (body!.attachments as string[] | undefined) ?? [])
        sessions.splice(sessions.indexOf(s), 1)
        sessions.unshift(s)
        return json({ started: true }, 202)
      }
      if (method === 'DELETE') {
        sessions.splice(sessions.indexOf(s), 1)
        return json({ deleted: id })
      }
      if (method === 'PUT') {
        if (!String(body!.title ?? '').trim()) return json({ error: 'title_required' }, 400)
        s.title = String(body!.title).trim()
        return json({ session: summary(s) })
      }
      return json({ ...summary(s), messages: s.messages })
    },
  }
  mockedFetch.mockImplementation(server.handle as typeof apiFetch)
  return server
}

const done = (seq: number, role: string, text: string, r: unknown = null): FakeMessage => ({
  seq,
  role,
  status: 'complete',
  text,
  reply: r,
  created_at: new Date().toISOString(),
})

function type(text: string) {
  fireEvent.change(screen.getByLabelText('Message'), { target: { value: text } })
  fireEvent.click(screen.getByRole('button', { name: 'Send' }))
}

/** Pick a model in the chat's searchable picker. */
function pickModel(name: string | RegExp) {
  fireEvent.click(screen.getByLabelText('Model'))
  const list = screen.getByRole('listbox', { name: 'Models' })
  fireEvent.mouseDown(within(list).getByRole('option', { name }))
}

describe('AskPanel (stored chats)', () => {
  beforeEach(() => {
    vi.resetAllMocks()
    // A laptop's window: the list of chats starts shown.
    Object.defineProperty(window, 'innerWidth', { configurable: true, value: 1400 })
    localStorage.removeItem('korestra.chat.rail')
    sessionStorage.clear()
    sessionStorage.setItem('korestra.review.project', 'p1')
  })

  it('shows a change the chat proposed and applies it only on the person\'s click', async () => {
    const server = fakeServer()
    server.seed('Header', [
      done(1, 'user', 'That is wrong: clients use the Authorization header now.'),
      done(
        2,
        'assistant',
        'I proposed the correction.',
        reply({
          sections: [{ text: 'I proposed the correction; apply it to change memory.', citations: [] }],
          actions: [
            {
              id: 'a1',
              kind: 'correct_memory',
              summary: 'Replace in project memory: "JWT in a token header" → "JWT in the Authorization header"',
              status: 'proposed',
            },
            { id: 'a2', kind: 'add_note', summary: 'Add a note to the references: "v2 API"', status: 'proposed' },
          ],
        }),
      ),
    ])
    render(<AskPanel />)
    fireEvent.click(await screen.findByText('Header'))
    const card = await screen.findByTestId('chat-action-a1')
    expect(card.textContent).toContain('JWT in the Authorization header')
    expect(card.textContent).toContain('Nothing changes until you apply it')
    expect(server.calls.some((c) => c.path.includes('chat-actions'))).toBe(false)
    fireEvent.click(within(card).getByRole('button', { name: 'Apply' }))
    await waitFor(() => expect(card.textContent).toContain('Applied'))
    expect(card.textContent).toContain('project memory corrected')
    expect(server.calls.some((c) => c.method === 'POST' && c.path.endsWith('/chat-actions/a1/apply'))).toBe(true)
    const note = screen.getByTestId('chat-action-a2')
    fireEvent.click(within(note).getByRole('button', { name: 'Dismiss' }))
    await waitFor(() => expect(note.textContent).toContain('Dismissed'))
    expect(within(note).queryByRole('button', { name: 'Apply' })).toBeNull()
  })

  it('applies a write draft as the card shows it: edits not saved yet are saved first', async () => {
    const server = fakeServer()
    const draft = { project_key: 'KILN', summary: 'Restart kiln 2', description: 'After the outage.' }
    server.seed('Kiln', [
      done(1, 'user', 'Open a Jira issue for the kiln restart.'),
      done(
        2,
        'assistant',
        'I drafted the issue.',
        reply({
          sections: [{ text: 'I drafted the issue; apply it to create it.', citations: [] }],
          actions: [
            { id: 'j1', kind: 'create_jira_issue', summary: 'Create a Jira issue: Restart kiln 2', status: 'proposed', draft },
          ],
        }),
      ),
    ])
    render(<AskPanel />)
    fireEvent.click(await screen.findByText('Kiln'))
    const card = await screen.findByTestId('chat-action-j1')
    fireEvent.change(within(card).getByLabelText('Summary'), { target: { value: 'Restart kiln 2 on Monday' } })
    fireEvent.click(within(card).getByRole('button', { name: 'Apply' }))
    await waitFor(() => expect(card.textContent).toContain('Applied'))
    const writes = server.calls.filter((c) => c.path.includes('/chat-actions/j1'))
    expect(writes.map((c) => c.method)).toEqual(['PATCH', 'POST'])
    expect(writes[0].body).toEqual({ ...draft, summary: 'Restart kiln 2 on Monday' })
    expect(writes[1].path).toBe('/api/v1/projects/p1/chat-actions/j1/apply')
  })

  it('shows full instructions and variable values (with secrets masked) in a custom agent proposal preview', async () => {
    const server = fakeServer()
    server.seed('Agent preview', [
      done(1, 'user', 'Create a release checker agent.'),
      done(
        2,
        'assistant',
        'Proposed the agent.',
        reply({
          sections: [{ text: 'Apply the card to create the agent.', citations: [] }],
          actions: [
            {
              id: 'ag1',
              kind: 'create_agent',
              summary: 'Create the agent "Release checker"',
              status: 'proposed',
              preview: {
                name: 'Release checker',
                instructions: '1. Check staging health.\n2. Verify canary metrics.\n3. Report release readiness.',
                variables: [
                  { name: 'STAGE_URL', secret: false, optional: false, set: true, value: 'https://staging.example.com' },
                  { name: 'API_KEY', secret: true, optional: false, set: true, value: '••••••••' },
                  { name: 'SLACK_HOOK', secret: true, optional: true, set: false, value: null },
                  { name: 'APPROVER', secret: false, optional: false, set: false, value: null },
                ],
              },
            },
          ],
        }),
      ),
    ])
    render(<AskPanel />)
    fireEvent.click(await screen.findByText('Agent preview'))
    const card = await screen.findByTestId('chat-action-ag1')
    const preview = within(card).getByTestId('chat-agent-preview')
    const instructions = within(preview).getByRole('region', { name: 'Agent instructions' })
    expect(instructions.textContent).toBe(
      '1. Check staging health.\n2. Verify canary metrics.\n3. Report release readiness.',
    )
    const vars = within(preview).getByTestId('chat-agent-preview-variables')
    expect(vars.textContent).toContain('STAGE_URL = https://staging.example.com')
    expect(vars.textContent).toContain('API_KEYsecret = ••••••••')
    expect(vars.textContent).toContain('SLACK_HOOKsecretoptional = not set (optional)')
    expect(vars.textContent).toContain('APPROVER = not set — fill in on Agents page')
  })

  it('copies the whole reply as Markdown, and downloads a file the chat wrote', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(navigator, 'clipboard', { value: { writeText }, configurable: true })
    const create = vi.fn(() => 'blob:report')
    Object.defineProperty(URL, 'createObjectURL', { value: create, configurable: true })
    Object.defineProperty(URL, 'revokeObjectURL', { value: vi.fn(), configurable: true })
    const server = fakeServer()
    server.seed('Report', [
      done(1, 'user', 'Write me a report.'),
      done(
        2,
        'assistant',
        'Done.',
        reply({
          sections: [
            { text: '## Report ready', citations: [] },
            { text: '- one **bold** item', citations: [] },
          ],
          files: [{ id: 'f1', name: 'report.md', media_type: 'text/markdown', size: 2048 }],
        }),
      ),
    ])
    render(<AskPanel />)
    fireEvent.click(await screen.findByText('Report'))
    fireEvent.click(await screen.findByRole('button', { name: 'Copy the whole reply as Markdown' }))
    await waitFor(() => expect(writeText).toHaveBeenCalledWith('## Report ready\n\n- one **bold** item'))
    const card = await screen.findByTestId('chat-file-f1')
    expect(card.textContent).toContain('report.md')
    expect(card.textContent).toContain('2.0 KB')
    fireEvent.click(within(card).getByRole('button', { name: 'Download' }))
    await waitFor(() => expect(create).toHaveBeenCalled())
    expect(server.calls.some((c) => c.path.endsWith('/chats/s1/files/f1'))).toBe(true)
    // Kept as a project upload, for the agent to read like any upload.
    fireEvent.click(within(card).getByRole('button', { name: 'Keep report.md in project uploads' }))
    await waitFor(() => expect(card.textContent).toContain('Kept in project uploads'))
    const kept = server.calls.find((c) => c.path.endsWith('/uploads/from-chat'))!
    expect(kept.body).toEqual({ session_id: 's1', file_id: 'f1' })
  })

  it('keeps a file attached to a question as a project upload', async () => {
    const server = fakeServer()
    server.seed('Plan', [
      {
        ...done(1, 'user', 'Read this.'),
        attachments: [{ id: 'att-9', name: 'plan.pdf', media_type: 'application/pdf', kind: 'document', size: 4096 }],
      },
      done(2, 'assistant', 'Read.', reply()),
    ])
    render(<AskPanel />)
    fireEvent.click(await screen.findByText('Plan'))
    fireEvent.click(await screen.findByRole('button', { name: 'Keep plan.pdf in project uploads' }))
    await waitFor(() => expect(screen.getByText('Kept in project uploads')).toBeTruthy())
    const kept = server.calls.find((c) => c.path.endsWith('/uploads/from-chat'))!
    expect(kept.body).toEqual({ attachment_id: 'att-9' })
  })

  it('shows the images a reply holds, drawn from its saved file and the chat attachment', async () => {
    const create = vi.fn((b: Blob) => `blob:${b.size}`)
    Object.defineProperty(URL, 'createObjectURL', { value: create, configurable: true })
    Object.defineProperty(URL, 'revokeObjectURL', { value: vi.fn(), configurable: true })
    const server = fakeServer()
    server.seed('Flow', [
      done(1, 'user', 'Show me the flow.'),
      done(
        2,
        'assistant',
        'x',
        reply({
          sections: [
            { text: 'The refund flow was redrawn.', citations: [] },
            { text: '![The refund flow](Labcdefgh2)', citations: [] },
            { text: '![Your sketch](Lsketch0001)', citations: [] },
          ],
          images: [
            { id: 'Labcdefgh2', name: 'flow.png', media_type: 'image/png', file: 'img1' },
            { id: 'Lsketch0001', name: 'sketch.png', media_type: 'image/png', attachment: 'a9' },
          ],
        }),
      ),
    ])
    render(<AskPanel />)
    fireEvent.click(await screen.findByText('Flow'))
    const imgs = await screen.findAllByRole('img')
    await waitFor(() => expect(imgs.every((i) => i.getAttribute('src')?.startsWith('blob:'))).toBe(true))
    expect(imgs.map((i) => i.getAttribute('alt'))).toEqual(['The refund flow', 'Your sketch'])
    expect(server.calls.some((c) => c.path.endsWith('/chats/s1/files/img1'))).toBe(true)
    expect(server.calls.some((c) => c.path.endsWith('/chat-attachments/a9'))).toBe(true)
  })

  it('attaches files by picker and paste, sends them with the question and shows them in the chat', async () => {
    Object.defineProperty(URL, 'createObjectURL', { value: vi.fn(() => 'blob:preview'), configurable: true })
    Object.defineProperty(URL, 'revokeObjectURL', { value: vi.fn(), configurable: true })
    const server = fakeServer()
    render(<AskPanel />)
    const picker = await screen.findByLabelText('Choose files to attach')
    const notes = new File(['# Plan'], 'notes.md', { type: 'text/markdown' })
    const extra = new File(['x'], 'extra.txt', { type: 'text/plain' })
    fireEvent.change(picker, { target: { files: [notes, extra] } })
    await waitFor(() => expect(screen.getAllByTestId('attachment-chip')).toHaveLength(2))
    await waitFor(() =>
      expect(screen.getAllByTestId('attachment-chip').every((c) => c.dataset.status === 'ready')).toBe(true),
    )
    const upload = server.calls.find((c) => c.path.endsWith('chat-attachments?name=notes.md'))
    expect(upload?.method).toBe('POST')

    // A screenshot pasted into the box is attached too.
    const shot = new File([new Uint8Array([137, 80, 78, 71])], 'screenshot.png', { type: 'image/png' })
    fireEvent.paste(screen.getByLabelText('Message'), { clipboardData: { files: [shot], getData: () => '' } })
    await waitFor(() => expect(screen.getAllByTestId('attachment-chip')).toHaveLength(3))

    // One is removed before sending: it is deleted on the server.
    await waitFor(() =>
      expect(screen.getAllByTestId('attachment-chip').every((c) => c.dataset.status === 'ready')).toBe(true),
    )
    fireEvent.click(screen.getByRole('button', { name: 'Remove extra.txt' }))
    await waitFor(() => expect(screen.getAllByTestId('attachment-chip')).toHaveLength(2))
    expect(server.calls.some((c) => c.method === 'DELETE' && /chat-attachments\/a\d+$/.test(c.path))).toBe(true)

    // A file that is too large says so and is not sent.
    fireEvent.change(picker, { target: { files: [new File(['0'], 'huge.bin')] } })
    expect(await screen.findByText(/too large/i)).toBeTruthy()

    // Files alone may be sent; the question carries the ready ones.
    const send = screen.getByRole('button', { name: 'Send' }) as HTMLButtonElement
    fireEvent.click(screen.getByRole('button', { name: 'Remove huge.bin' }))
    expect(send.disabled).toBe(false)
    type('What do these say?')
    await waitFor(() => expect(server.calls.some((c) => c.method === 'POST' && c.path === '/api/v1/projects/p1/chats')).toBe(true))
    const posted = server.calls.find((c) => c.method === 'POST' && c.path === '/api/v1/projects/p1/chats')!
    expect(posted.body!.attachments).toHaveLength(2)
    expect(posted.body!.message).toBe('What do these say?')

    // The sent message shows its files; the composer is empty again.
    const sent = await screen.findByTestId('user-message')
    await waitFor(() => expect(within(sent).getByText('notes.md')).toBeTruthy())
    expect(within(sent).getByText('screenshot.png')).toBeTruthy()
    expect(screen.queryAllByTestId('attachment-chip')).toHaveLength(0)
  })

  it("attaches an image only for a model that reads images, and holds it when switched to one that does not", async () => {
    Object.defineProperty(URL, 'createObjectURL', { value: vi.fn(() => 'blob:preview'), configurable: true })
    Object.defineProperty(URL, 'revokeObjectURL', { value: vi.fn(), configurable: true })
    const server = fakeServer()
    localStorage.clear()
    const models = {
      configured: true,
      provider: 'openai',
      default_model: 'text-only',
      default_effort: null,
      note: null,
      models: [
        { id: 'text-only', label: 'Text Only', context_tokens: 64000, efforts: [], inputs: [] },
        { id: 'sees', label: 'Sees', context_tokens: 64000, efforts: [], inputs: ['image'] },
      ],
    }
    mockedFetch.mockImplementation(((path: string, init?: RequestInit) =>
      path === '/api/v1/models'
        ? Promise.resolve(new Response(JSON.stringify(models), { status: 200 }))
        : server.handle(path, init)) as typeof apiFetch)
    render(<AskPanel />)
    await screen.findByLabelText('Model')
    const picker = screen.getByLabelText('Choose files to attach')
    const shot = () => new File([new Uint8Array([137, 80, 78, 71])], 'shot.png', { type: 'image/png' })

    // The default model reads no images: the file is not even uploaded.
    fireEvent.change(picker, { target: { files: [shot()] } })
    expect(await screen.findByText(/cannot read images/i)).toBeTruthy()
    expect(server.calls.some((c) => c.path.includes('chat-attachments?name='))).toBe(false)
    fireEvent.click(screen.getByRole('button', { name: 'Remove shot.png' }))

    // One that sees: uploaded and sendable.
    pickModel(/^Sees/)
    fireEvent.change(picker, { target: { files: [shot()] } })
    await waitFor(() => expect(screen.getByTestId('attachment-chip').dataset.status).toBe('ready'))
    const send = screen.getByRole('button', { name: 'Send' }) as HTMLButtonElement
    expect(send.disabled).toBe(false)

    // Switched back: held, and said why.
    pickModel(/^Default/)
    expect(await screen.findByTestId('attachments-blocked')).toBeTruthy()
    expect(screen.getByTestId('attachments-blocked').textContent).toMatch(/Text Only cannot read.*shot\.png/)
    expect(send.disabled).toBe(true)
  })

  it('counts characters near the limit and holds a message that is too long', async () => {
    fakeServer()
    render(<AskPanel />)
    const box = await screen.findByLabelText('Message')
    fireEvent.change(box, { target: { value: 'a'.repeat(95_000) } })
    expect(screen.getByTestId('char-count').textContent).toBe('95,000 / 100,000')
    fireEvent.change(box, { target: { value: 'a'.repeat(100_001) } })
    expect((screen.getByRole('button', { name: 'Send' }) as HTMLButtonElement).disabled).toBe(true)
  })

  it('hides the list of chats on request, and remembers it', async () => {
    fakeServer()
    localStorage.removeItem('korestra.chat.rail')
    const view = render(<AskPanel />)
    const toggle = await screen.findByTestId('chat-rail-toggle')
    const rail = screen.getByRole('complementary', { name: 'Chats' })
    expect(toggle.getAttribute('aria-expanded')).toBe('true')
    fireEvent.click(toggle)
    expect(rail.hidden).toBe(true)
    expect(toggle.getAttribute('aria-expanded')).toBe('false')
    expect(localStorage.getItem('korestra.chat.rail')).toBe('0')
    view.unmount()
    render(<AskPanel />)
    expect((await screen.findByTestId('chat-rail-toggle')).getAttribute('aria-expanded')).toBe('false')
    localStorage.removeItem('korestra.chat.rail')
  })

  it('lists stored chats and continues one from where it left off', async () => {
    const server = fakeServer()
    server.seed('How are tokens sent?', [
      done(1, 'user', 'How are tokens sent?'),
      done(2, 'assistant', 'Tokens go in a token header.', reply()),
    ])
    render(<AskPanel pollMs={20} />)
    fireEvent.click(await screen.findByText('How are tokens sent?', { selector: '.chat-rail-title' }))
    await waitFor(() => expect(screen.getByTestId('assistant-message').textContent).toContain('token header'))

    type('Why that header?')
    await waitFor(() => expect(server.calls.some((c) => c.path === '/api/v1/projects/p1/chats/s1/messages')).toBe(true))
    const sent = server.calls.find((c) => c.path.endsWith('/messages'))!
    expect(sent.body).toEqual({ message: 'Why that header?', include_sources: true, include_pending: false })
    await waitFor(() => expect(screen.getByTestId('thinking')).toBeTruthy())
    server.finish('s1', reply({ sections: [{ text: 'Because of the proxy.', citations: [] }] }))
    await waitFor(() => expect(screen.getByText(/Because of the proxy/)).toBeTruthy())
    expect(screen.getAllByTestId('user-message')).toHaveLength(2)
  })

  // A reply going the wrong way can be stopped, and a follow-up can be sent.
  it('stops a reply being written, keeps what was written as stopped, and a follow-up can be sent', async () => {
    const server = fakeServer()
    server.seed('How are tokens sent?', [
      done(1, 'user', 'How are tokens sent?'),
      { seq: 2, role: 'assistant', status: 'pending', text: '', reply: null, created_at: new Date().toISOString() },
    ])
    sessionStorage.setItem('korestra.chat.active.p1', 's1')
    render(<AskPanel pollMs={20} />)
    // While it is written, Send is Stop.
    const stop = await screen.findByTestId('chat-stop')
    expect(screen.queryByRole('button', { name: 'Send' })).toBeNull()
    fireEvent.click(stop)
    await waitFor(() => expect(server.calls.some((c) => c.path === '/api/v1/projects/p1/chats/s1/stop' && c.method === 'POST')).toBe(true))
    const stopped = await screen.findByTestId('stopped-message')
    expect(stopped.textContent).toContain('Tokens are about billing')
    expect(stopped.textContent).toContain('Stopped by you')
    // Send is back, and the follow-up goes to the same chat.
    expect(screen.queryByTestId('chat-stop')).toBeNull()
    type('No — I mean the API token header.')
    await waitFor(() => expect(server.calls.some((c) => c.path === '/api/v1/projects/p1/chats/s1/messages')).toBe(true))
  })

  // Each reply shows its cost, and the chat its total.
  it("shows what each reply cost and the chat's total", async () => {
    const server = fakeServer()
    const spend = (input: number, read: number, write: number, output: number, cost: number | null) => ({
      model: 'test-model',
      usage: { calls: 2, input, cache_read: read, cache_write: write, output },
      cost_usd: cost,
      price_source: cost === null ? 'unknown' : 'provider',
    })
    server.seed('How are tokens sent?', [
      done(1, 'user', 'How are tokens sent?'),
      done(2, 'assistant', 'Tokens go in a token header.', reply({ usage: spend(12000, 8000, 1000, 900, 0.0185) })),
      done(3, 'user', 'Why?'),
      done(
        4,
        'assistant',
        'Because of the proxy.',
        reply({
          usage: spend(3000, 0, 0, 100, 0.5),
          context: { used_tokens: 210000, window_tokens: 500000, percent: 42, compact_at: 90 },
        }),
      ),
    ])
    render(<AskPanel pollMs={20} />)
    fireEvent.click(await screen.findByText('How are tokens sent?', { selector: '.chat-rail-title' }))
    await waitFor(() => expect(screen.getAllByTestId('reply-cost')).toHaveLength(2))
    const [first, second] = screen.getAllByTestId('reply-cost')
    // Tokens and cost are details, folded under each reply.
    expect((first.closest('details') as HTMLDetailsElement | null)?.open).toBe(false)
    expect(first.textContent).toContain('12.0k in (8.0k cache read, 1.0k cache write)')
    expect(first.textContent).toContain('$0.0185')
    expect(second.textContent).toContain('$0.50')
    const total = screen.getByTestId('chat-cost')
    expect(total.textContent).toContain('4 model calls')
    expect(total.textContent).toContain('$0.52')
    // How full the context is, from the last reply.
    expect(screen.getByTestId('context-meter').textContent).toContain('Context 42%')
  })

  it('keeps two chats thinking at once', async () => {
    const server = fakeServer()
    render(<AskPanel pollMs={20} />)
    await screen.findByText('Your chats will appear here.')
    type('First question')
    await waitFor(() => expect(screen.getByTestId('thinking')).toBeTruthy())
    // While the first is still composing, start another chat and ask there.
    fireEvent.click(screen.getByRole('button', { name: /New chat/ }))
    type('Second question')
    await waitFor(() =>
      expect(screen.getAllByTestId('chat-session').filter((e) => e.dataset.pending === 'true')).toHaveLength(2),
    )
    server.finish('s1')
    await waitFor(() => expect(screen.getByText('new reply')).toBeTruthy())
    server.finish('s2', reply({ sections: [{ text: 'Second answer.', citations: [] }] }))
    await waitFor(() => expect(screen.getByText(/Second answer/)).toBeTruthy())
  })

  it('renders untrusted text as text, labels sources, and opens claim history', async () => {
    const server = fakeServer()
    server.seed('q', [
      done(1, 'user', 'q'),
      done(
        2,
        'assistant',
        'x',
        reply({
          sections: [
            { text: '<script>alert(1)</script> Clients send the JWT in a token header.', citations: [claimCitation] },
            { text: 'A commit sets tokens to expire after an hour.', citations: [sourceCitation] },
          ],
        }),
      ),
    ])
    sessionStorage.setItem('korestra.chat.active.p1', 's1')
    render(<AskPanel pollMs={20} />)
    await waitFor(() => expect(screen.getByTestId('assistant-message')).toBeTruthy())
    expect(document.querySelector('script')).toBeNull()
    expect(screen.getByTestId('assistant-message').textContent).toContain('<script>alert(1)</script>')
    expect(screen.getByText('uses unreviewed sources')).toBeTruthy()

    fireEvent.click(screen.getByRole('button', { name: 'Source 2' }))
    const sources = screen.getByTestId('sources')
    expect(sources.textContent).toContain('unreviewed source · github')
    expect(sources.textContent).toContain("expiresIn: '1h'")
    fireEvent.click(within(sources).getByRole('button', { name: /Show history for c-1/ }))
    await waitFor(() => expect(screen.getByTestId('timeline').textContent).toContain('retry policy allows three attempts'))
  })

  it('says how fresh each citation is: current or withdrawn, history, and the source date', async () => {
    const server = fakeServer()
    server.seed('q', [
      done(1, 'user', 'q'),
      done(
        2,
        'assistant',
        'x',
        reply({
          sections: [
            {
              text: 'Clients send the JWT in a token header.',
              citations: [{ ...claimCitation, status: 'withdrawn', source_date: '2026-08-03' }],
            },
            {
              text: 'It was renamed once.',
              citations: [{ ...sourceCitation, label: 'history · slack · 2026-07-01', status: 'history', source_date: '2026-07-01' }],
            },
          ],
        }),
      ),
    ])
    sessionStorage.setItem('korestra.chat.active.p1', 's1')
    render(<AskPanel pollMs={20} />)
    await waitFor(() => expect(screen.getByTestId('assistant-message')).toBeTruthy())
    fireEvent.click(screen.getByRole('button', { name: 'Source 1' }))
    const sources = screen.getByTestId('sources')
    const fresh = within(sources).getAllByTestId('citation-freshness').map((e) => e.textContent)
    expect(fresh[0]).toContain('no longer in memory')
    expect(fresh[0]).toContain('2026-08-03')
    expect(fresh[1]).toContain('history')
  })

  it('shows a withdrawn answer as withdrawn, with no text', async () => {
    const server = fakeServer()
    server.seed('q', [
      done(1, 'user', 'q'),
      { seq: 2, role: 'assistant', status: 'withdrawn', text: '', reply: null, created_at: new Date().toISOString() },
    ])
    sessionStorage.setItem('korestra.chat.active.p1', 's1')
    render(<AskPanel pollMs={20} />)
    await waitFor(() => expect(screen.getByTestId('withdrawn')).toBeTruthy())
  })

  it('says plainly when a reply is approved memory only', async () => {
    const server = fakeServer()
    server.seed('q', [
      done(1, 'user', 'q'),
      done(
        2,
        'assistant',
        'x',
        reply({
          mode: 'extractive',
          model: null,
          abstained: true,
          sections: [{ text: 'No answer from approved memory: no supported evidence.', citations: [] }],
          notes: ['No model is configured, so this is approved memory only.'],
        }),
      ),
    ])
    sessionStorage.setItem('korestra.chat.active.p1', 's1')
    render(<AskPanel pollMs={20} />)
    await waitFor(() => expect(screen.getByText('approved memory only')).toBeTruthy())
    expect(screen.getByTestId('assistant-message').textContent).toContain('No model is configured')
  })

  it('renames a chat in the rail and finds chats by what was said in them', async () => {
    const server = fakeServer()
    server.seed('Another chat', [done(1, 'user', 'nothing here')])
    server.seed('Old chat', [done(1, 'user', 'What is the zebra rollout plan?')])
    render(<AskPanel pollMs={20} />)
    fireEvent.click(await screen.findByRole('button', { name: 'Rename chat Old chat' }))
    const field = screen.getByLabelText('Chat title')
    fireEvent.change(field, { target: { value: 'Zebra notes' } })
    fireEvent.keyDown(field, { key: 'Enter' })
    await waitFor(() => expect(screen.getByRole('button', { name: 'Rename chat Zebra notes' })).toBeTruthy())
    expect(server.calls.some((c) => c.method === 'PUT' && c.body?.title === 'Zebra notes')).toBe(true)

    // Escape leaves the title as it was.
    fireEvent.click(screen.getByRole('button', { name: 'Rename chat Zebra notes' }))
    fireEvent.change(screen.getByLabelText('Chat title'), { target: { value: 'Never saved' } })
    fireEvent.keyDown(screen.getByLabelText('Chat title'), { key: 'Escape' })
    expect(screen.queryByText('Never saved')).toBeNull()

    fireEvent.change(screen.getByLabelText('Search chats'), { target: { value: 'rollout' } })
    const results = await screen.findByTestId('chat-search-results')
    await waitFor(() => expect(within(results).getByText(/zebra rollout plan/)).toBeTruthy())
    expect(within(results).queryByText('Another chat')).toBeNull()
    expect(server.calls.some((c) => c.path.endsWith('/chats?q=rollout'))).toBe(true)

    fireEvent.change(screen.getByLabelText('Search chats'), { target: { value: 'giraffe' } })
    await waitFor(() => expect(screen.getByText('No chat holds those words.')).toBeTruthy())
    fireEvent.change(screen.getByLabelText('Search chats'), { target: { value: '' } })
    await waitFor(() => expect(screen.getByText('Another chat')).toBeTruthy())
  })

  it('with no chats yet, says what to ask and where chats will be', async () => {
    fakeServer()
    render(<AskPanel pollMs={20} />)
    expect(await screen.findByText('Your chats will appear here.')).toBeTruthy()
    expect(screen.getByText('What do you want to know?')).toBeTruthy()
    expect(screen.getByRole('button', { name: 'What is this project?' })).toBeTruthy()
  })

  it('deletes a chat after confirmation', async () => {
    const server = fakeServer()
    server.seed('Old chat', [done(1, 'user', 'Old chat')])
    render(<AskPanel pollMs={20} />)
    fireEvent.click(await screen.findByRole('button', { name: 'Delete chat Old chat' }))
    // Korestra's own dialog, not the browser's.
    const dialog = await screen.findByTestId('confirm-dialog')
    fireEvent.click(within(dialog).getByRole('button', { name: 'Delete' }))
    await waitFor(() => expect(screen.queryByText('Old chat')).toBeNull())
    expect(server.sessions).toHaveLength(0)
  })

  it('keeps the question and invents nothing when sending fails', async () => {
    const server = fakeServer()
    server.failNext = { status: 400, error: 'message_contains_secret' }
    render(<AskPanel pollMs={20} />)
    await screen.findByText('Your chats will appear here.')
    type('why does ghp_x fail')
    await waitFor(() => expect(screen.getByTestId('ask-error').textContent).toMatch(/credential/))
    expect(screen.queryByTestId('assistant-message')).toBeNull()
    expect((screen.getByLabelText('Message') as HTMLTextAreaElement).value).toBe('why does ghp_x fail')
  })

  it('shows the tools a reply used, and live progress while it works', async () => {
    const server = fakeServer()
    server.seed('q', [
      done(1, 'user', 'q'),
      done(
        2,
        'assistant',
        'x',
        reply({
          steps: [
            { tool: 'search_memory', detail: 'JWT header', outcome: '1 memory item' },
            { tool: 'github_read_file', detail: 'auth/token.js', outcome: '12 lines' },
            {
              tool: 'slack_read_channel',
              detail: 'CIMG',
              outcome: '2 messages · 2 images given to the model, not screened for secrets',
              images_unscreened: 2,
            },
          ],
        }),
      ),
      done(3, 'user', 'and then?'),
      {
        seq: 4,
        role: 'assistant',
        status: 'pending',
        text: '',
        reply: { progress: [{ tool: 'search_sources', detail: 'token expiry', outcome: '3 excerpts' }] },
        created_at: new Date().toISOString(),
      },
    ])
    sessionStorage.setItem('korestra.chat.active.p1', 's1')
    render(<AskPanel pollMs={20} />)
    await waitFor(() => expect(screen.getByTestId('thinking').textContent).toContain('Searched references'))
    expect(screen.getByTestId('thinking').textContent).toContain('3 excerpts')
    fireEvent.click(screen.getByRole('button', { name: /Used 3 tools/ }))
    const steps = within(screen.getByTestId('assistant-message')).getByTestId('steps')
    expect(steps.textContent).toContain('Read GitHub file')
    expect(steps.textContent).toContain('auth/token.js')
    // Images given as they are say so, never "scrubbed".
    expect(within(steps).getByTestId('images-unscreened').textContent).toBe('images not screened')
    expect(steps.textContent).toContain('not screened for secrets')
  })

  it('shows what the allow-list check found on the Run card, before the click', async () => {
    const server = fakeServer()
    server.seed('cmd', [
      done(1, 'user', 'greet'),
      {
        seq: 2,
        role: 'assistant',
        status: 'pending',
        text: '',
        reply: {
          approval: {
            id: 'ap-1',
            command: 'echo greet $GREETING',
            place: 'this machine',
            check: "On this project's chat allow-list: every part begins with one of echo greet, git status.",
          },
        },
        created_at: new Date().toISOString(),
      },
    ])
    sessionStorage.setItem('korestra.chat.active.p1', 's1')
    render(<AskPanel pollMs={20} />)
    const card = await screen.findByTestId('command-approval')
    expect(within(card).getByTestId('approval-check').textContent).toContain('allow-list')
    expect(card.textContent).toContain('echo greet $GREETING')
  })

  it('offers always-allow tool and always-allow server choices on an MCP tool approval card', async () => {
    const server = fakeServer()
    server.seed('mcp', [
      done(1, 'user', 'create a note'),
      {
        seq: 2,
        role: 'assistant',
        status: 'pending',
        text: '',
        reply: {
          approval: {
            id: 'ap-mcp-1',
            command: 'mcp fake add_note',
            place: 'MCP server fake',
            check: 'This tool may change another system. It runs only if you allow it.',
            mcp: { server: 'fake', tool: 'add_note' },
          },
        },
        created_at: new Date().toISOString(),
      },
    ])
    sessionStorage.setItem('korestra.chat.active.p1', 's1')
    render(<AskPanel pollMs={20} />)
    const card = await screen.findByTestId('command-approval')
    expect(card.textContent).toContain('Allow this MCP tool?')
    expect(within(card).getByTestId('approve-mcp-tool').textContent).toContain('Always allow add_note')
    expect(within(card).getByTestId('approve-mcp-server').textContent).toContain('Always allow all from fake')
    fireEvent.click(within(card).getByTestId('approve-mcp-server'))
    await waitFor(() =>
      expect(
        server.calls.some(
          (c) =>
            c.method === 'POST' &&
            c.path.endsWith('/approvals/ap-mcp-1') &&
            JSON.stringify(c.body) === JSON.stringify({ run: true, always_allow: 'server' }),
        ),
      ).toBe(true),
    )
  })

  it('opens a command step to the whole command and its output', async () => {
    const server = fakeServer()
    const long = `kubectl -n payments rollout status deploy/api --timeout=120s && ${'echo checked; '.repeat(12)}`
    server.seed('check', [
      done(1, 'user', 'check'),
      done(
        2,
        'assistant',
        'x',
        reply({
          steps: [
            { tool: 'search_memory', detail: 'deploy', outcome: '1 memory item' },
            {
              tool: 'run_command',
              detail: long.slice(0, 120),
              outcome: 'exit code 1',
              command: {
                command: long,
                cwd: '/srv/app',
                place: 'build-1',
                status: 'exit code 1',
                output: 'Waiting for rollout\n--- stderr ---\nerror: deployment "api" exceeded its progress deadline',
              },
            },
          ],
        }),
      ),
    ])
    sessionStorage.setItem('korestra.chat.active.p1', 's1')
    render(<AskPanel pollMs={20} />)
    fireEvent.click(await screen.findByRole('button', { name: /Used 2 tools/ }))
    const steps = within(screen.getByTestId('assistant-message')).getByTestId('steps')
    // Only the command step opens, and it starts closed.
    const open = within(steps).getByRole('button', { name: /Show the command and its output/ })
    expect(open.getAttribute('aria-expanded')).toBe('false')
    expect(within(steps).queryByTestId('step-command')).toBeNull()
    fireEvent.click(open)
    expect(open.getAttribute('aria-expanded')).toBe('true')
    const shown = within(steps).getByTestId('step-command')
    expect(shown.textContent).toContain(`$ ${long}`)
    expect(shown.textContent).toContain('build-1')
    expect(shown.textContent).toContain('/srv/app')
    expect(shown.textContent).toContain('exceeded its progress deadline')
    fireEvent.click(open)
    expect(within(steps).queryByTestId('step-command')).toBeNull()
  })

  it('does not mark a greeting as uncited', async () => {
    const server = fakeServer()
    server.seed('Hi', [
      done(1, 'user', 'Hi'),
      done(2, 'assistant', 'Hello!', reply({ sections: [{ text: 'Hello! Ask me anything.', citations: [] }], steps: [] })),
    ])
    sessionStorage.setItem('korestra.chat.active.p1', 's1')
    render(<AskPanel pollMs={20} />)
    await waitFor(() => expect(screen.getByText(/Hello! Ask me anything/)).toBeTruthy())
    expect(screen.queryByText('uncited')).toBeNull()
    expect(screen.getByText('answered without looking anything up')).toBeTruthy()
  })

  it("offers the provider's models with their efforts, and a message carries the choice", async () => {
    const server = fakeServer()
    localStorage.clear()
    const models = {
      configured: true,
      provider: 'openai',
      default_model: 'model-a',
      default_effort: 'medium',
      note: null,
      models: [
        { id: 'model-a', label: 'Model A', context_tokens: 64000, efforts: ['none', 'low', 'medium', 'high'] },
        { id: 'model-b', label: 'Model B', context_tokens: 1000000, efforts: ['low', 'high', 'max'] },
      ],
    }
    mockedFetch.mockImplementation(((path: string, init?: RequestInit) =>
      path === '/api/v1/models'
        ? Promise.resolve(new Response(JSON.stringify(models), { status: 200 }))
        : server.handle(path, init)) as typeof apiFetch)
    render(<AskPanel pollMs={20} />)
    const model = (await screen.findByLabelText('Model')) as HTMLButtonElement
    expect(model.dataset.value).toBe('')
    fireEvent.click(model)
    const list = screen.getByRole('listbox', { name: 'Models' })
    expect(within(list).getByRole('option', { name: /Default — Model A/ })).toBeTruthy()
    expect(within(list).getByRole('option', { name: /Model B.*1M tokens/ })).toBeTruthy()
    // Typing finds a model among hundreds.
    fireEvent.change(screen.getByLabelText('Search models'), { target: { value: 'model b' } })
    expect(within(list).getAllByRole('option')).toHaveLength(1)
    fireEvent.mouseDown(within(list).getByRole('option', { name: /Model B/ }))
    expect(model.dataset.value).toBe('model-b')
    const effort = screen.getByLabelText('Reasoning effort') as HTMLSelectElement
    const offered = within(effort)
      .getAllByRole('option')
      .map((o) => (o as HTMLOptionElement).value)
    expect(offered).toEqual(['', 'low', 'high', 'max'])
    fireEvent.change(effort, { target: { value: 'high' } })

    type('Which provider handles card payments?')
    await waitFor(() => expect(server.calls.some((c) => c.method === 'POST')).toBe(true))
    const sent = server.calls.find((c) => c.method === 'POST')!
    expect(sent.body).toEqual({
      message: 'Which provider handles card payments?',
      include_sources: true,
      include_pending: false,
      model: 'model-b',
      effort: 'high',
    })
    server.finish('s1', reply({ model: 'model-b', effort: 'high' }))
    await waitFor(() => expect(screen.getByText(/Model B · effort high/)).toBeTruthy())
    expect(localStorage.getItem('korestra.chat.model')).toBe('model-b')
  })

  it('says when the configured model is not offered, and one click uses the suggestion', async () => {
    const server = fakeServer()
    localStorage.clear()
    const models = {
      configured: true,
      provider: 'openai',
      default_model: 'qwen-3.7-flash',
      default_effort: null,
      default_offered: false,
      suggestion: 'qwen3.7-flash',
      note: "'qwen-3.7-flash' is not offered by the endpoint — did you mean 'qwen3.7-flash'?",
      models: [{ id: 'qwen3.7-flash', label: 'Qwen3.7 Flash', context_tokens: null, efforts: ['low', 'high'] }],
    }
    mockedFetch.mockImplementation(((path: string, init?: RequestInit) =>
      path === '/api/v1/models'
        ? Promise.resolve(new Response(JSON.stringify(models), { status: 200 }))
        : server.handle(path, init)) as typeof apiFetch)
    render(<AskPanel pollMs={20} />)
    const warning = await screen.findByTestId('model-warning')
    expect(warning.textContent).toContain("'qwen-3.7-flash' is not offered")
    const model = screen.getByLabelText('Model') as HTMLButtonElement
    fireEvent.click(model)
    expect(within(screen.getByRole('listbox', { name: 'Models' })).getByRole('option', { name: /not offered/ })).toBeTruthy()
    fireEvent.click(model)
    fireEvent.click(within(warning).getByRole('button', { name: 'Use Qwen3.7 Flash' }))
    expect(model.dataset.value).toBe('qwen3.7-flash')
    expect(screen.queryByTestId('model-warning')).toBeNull()
  })

  it('names where each source comes from and links to the original', async () => {
    const server = fakeServer()
    server.seed('q', [
      done(1, 'user', 'q'),
      done(
        2,
        'assistant',
        'x',
        reply({
          sections: [
            {
              text: 'Orders are stored in MongoDB.',
              citations: [
                {
                  ...claimCitation,
                  locator: '1572865#chars=758-1007',
                  source_provider: 'confluence',
                  source_title: 'Architecture overview',
                  source_url: 'https://acme.atlassian.net/wiki/pages/viewpage.action?pageId=1572865',
                },
              ],
            },
          ],
        }),
      ),
    ])
    sessionStorage.setItem('korestra.chat.active.p1', 's1')
    render(<AskPanel pollMs={20} />)
    await waitFor(() => expect(screen.getByTestId('assistant-message')).toBeTruthy())
    fireEvent.click(screen.getByRole('button', { name: 'Source 1' }))
    const sources = screen.getByTestId('sources')
    expect(sources.textContent).toContain('Confluence · Architecture overview')
    const link = within(sources).getByRole('link', { name: /Architecture overview/ }) as HTMLAnchorElement
    expect(link.href).toBe('https://acme.atlassian.net/wiki/pages/viewpage.action?pageId=1572865')
    expect(link.target).toBe('_blank')
    expect(link.rel).toContain('noopener')
  })

  it('shows a web page a reply read as the web, with its title and a link', async () => {
    const server = fakeServer()
    server.seed('q', [
      done(1, 'user', 'q'),
      done(
        2,
        'assistant',
        'x',
        reply({
          sections: [
            {
              text: 'POST /refunds creates a refund.',
              citations: [
                {
                  ref_id: 'L1',
                  kind: 'web',
                  claim_id: null,
                  revision_id: null,
                  locator: 'web https://api.example.com/openapi.json',
                  quote: '"summary": "Create a refund"',
                  label: 'web · api.example.com',
                  source_provider: 'web',
                  source_title: 'Payments API',
                  source_url: 'https://api.example.com/openapi.json',
                },
              ],
            },
          ],
        }),
      ),
    ])
    sessionStorage.setItem('korestra.chat.active.p1', 's1')
    render(<AskPanel pollMs={20} />)
    await waitFor(() => expect(screen.getByTestId('assistant-message')).toBeTruthy())
    const cite = screen.getByRole('button', { name: 'Source 1' })
    expect(cite.className).toContain('code')
    fireEvent.click(cite)
    const sources = screen.getByTestId('sources')
    expect(sources.textContent).toContain('web · api.example.com')
    const link = within(sources).getByRole('link', { name: /Web · Payments API/ }) as HTMLAnchorElement
    expect(link.href).toBe('https://api.example.com/openapi.json')
  })

  // A command's card once said the command three times, its
  // output was flagged "uses unreviewed sources", and every uncited
  // paragraph carried an "uncited" tag.
  it('shows a command once, without the unreviewed-sources flag or uncited tags', async () => {
    const server = fakeServer()
    server.seed('q', [
      done(1, 'user', 'q'),
      done(
        2,
        'assistant',
        'x',
        reply({
          sections: [
            {
              text: 'The service answers.',
              citations: [
                {
                  ref_id: 'Lcmd00001',
                  kind: 'command',
                  claim_id: null,
                  revision_id: null,
                  locator: 'command curl -s localhost:8080/health',
                  quote: 'ok',
                  label: 'command · this machine',
                  source_provider: 'command',
                  source_title: 'curl -s localhost:8080/health',
                  source_url: null,
                },
              ],
            },
            { text: 'Nothing else needs doing.', citations: [] },
          ],
        }),
      ),
    ])
    sessionStorage.setItem('korestra.chat.active.p1', 's1')
    render(<AskPanel pollMs={20} />)
    await waitFor(() => expect(screen.getByTestId('assistant-message')).toBeTruthy())
    const message = screen.getByTestId('assistant-message')
    expect(message.textContent).not.toContain('uses unreviewed sources')
    expect(message.textContent).not.toContain('uncited')
    fireEvent.click(screen.getByRole('button', { name: 'Source 1' }))
    const sources = screen.getByTestId('sources')
    const said = (sources.textContent ?? '').split('curl -s localhost:8080/health').length - 1
    expect(said, sources.textContent ?? '').toBe(1)
  })

  it('shows what the reply is doing live, and streams its text as the model writes', async () => {
    const server = fakeServer()
    let push: (chunk: string) => void = () => {}
    const events = new ReadableStream<Uint8Array>({
      start(controller) {
        const enc = new TextEncoder()
        push = (chunk) => controller.enqueue(enc.encode(chunk))
      },
    })
    mockedFetch.mockImplementation(((path: string, init?: RequestInit) =>
      path.endsWith('/events')
        ? Promise.resolve(new Response(events, { status: 200, headers: { 'content-type': 'text/event-stream' } }))
        : server.handle(path, init)) as typeof apiFetch)
    render(<AskPanel pollMs={20} />)
    await screen.findByText('Your chats will appear here.')
    type('Which header carries the JWT?')
    await waitFor(() => expect(screen.getByTestId('thinking')).toBeTruthy())

    push('event: snapshot\ndata: {"status":"Starting…","steps":[],"running":null,"text":"","done":false}\n\n')
    push('event: status\ndata: {"text":"Asking qwen3.7-flash…"}\n\n')
    push('event: tool\ndata: {"phase":"start","tool":"search_memory","detail":"JWT header"}\n\n')
    push('event: context\ndata: {"used_tokens":61000,"window_tokens":100000,"percent":61,"compact_at":90}\n\n')
    push(
      'event: usage\ndata: {"model":"qwen3.7-flash","usage":{"calls":1,"input":1200,"cache_read":0,"cache_write":0,"output":300},"cost_usd":0.0025,"price_source":"settings"}\n\n',
    )
    await waitFor(() => expect(screen.getByTestId('live-status').textContent).toContain('Asking qwen3.7-flash'))
    // The context fills as the turn goes, shown live.
    await waitFor(() => expect(screen.getByTestId('context-meter').textContent).toContain('Context 61%'))
    // Usage and cost show live right after the 1st model call, before the reply finishes.
    await waitFor(() => expect(screen.getByTestId('chat-cost').textContent).toContain('1 model call'))
    expect(screen.getByTestId('chat-cost').textContent).toContain('$0.0025')
    expect(screen.getByTestId('steps').textContent).toContain('Searching memory')
    expect(screen.getByTestId('steps').textContent).toContain('JWT header')

    push('event: tool\ndata: {"phase":"done","tool":"search_memory","detail":"JWT header","outcome":"1 memory item"}\n\n')
    push('event: text\ndata: {"delta":"Clients send the JWT in a `token` "}\n\n')
    await waitFor(() => expect(screen.getByTestId('live-text').textContent).toContain('Clients send the JWT'))
    expect(screen.getByTestId('steps').textContent).toContain('1 memory item')
    push('event: text\ndata: {"delta":"header [M1]."}\n\n')
    await waitFor(() => expect(screen.getByTestId('live-text').textContent).toContain('header'))
    expect(screen.getByTestId('live-text').querySelector('code')?.textContent).toBe('token')

    // Done: the verified reply replaces the streamed text.
    server.finish('s1', reply({ sections: [{ text: 'Clients send the JWT in a `token` header.', citations: [claimCitation] }] }))
    push('event: done\ndata: {}\n\n')
    await waitFor(() => expect(screen.getByTestId('assistant-message').textContent).toContain('header'))
    expect(screen.queryByTestId('live-text')).toBeNull()
    expect(screen.getByTestId('assistant-message').querySelector('code')?.textContent).toBe('token')
  })

  it('keeps the streamed text until the verified reply has loaded', async () => {
    // Seen live: on "done" the page briefly fell back to the stored progress,
    // which is written at most every 0.7 s, so the text jumped back.
    const server = fakeServer()
    let push: (chunk: string) => void = () => {}
    const events = new ReadableStream<Uint8Array>({
      start(controller) {
        const enc = new TextEncoder()
        push = (chunk) => controller.enqueue(enc.encode(chunk))
      },
    })
    mockedFetch.mockImplementation(((path: string, init?: RequestInit) =>
      path.endsWith('/events')
        ? Promise.resolve(new Response(events, { status: 200, headers: { 'content-type': 'text/event-stream' } }))
        : server.handle(path, init)) as typeof apiFetch)
    render(<AskPanel pollMs={20} />)
    await screen.findByText('Your chats will appear here.')
    type('Which header carries the JWT?')
    await waitFor(() => expect(screen.getByTestId('thinking')).toBeTruthy())
    // The stored progress lags behind the stream.
    const pending = server.sessions[0].messages.find((m) => m.status === 'pending')!
    pending.reply = { status: 'Writing the answer…', progress: [], running: null, text: 'Clients' } as never
    push('event: text\ndata: {"delta":"Clients send the JWT in a `token` header."}\n\n')
    await waitFor(() => expect(screen.getByTestId('live-text').textContent).toContain('token header'))
    push('event: done\ndata: {}\n\n')
    // The reply is not stored yet: the page must keep what was streamed.
    await new Promise((r) => setTimeout(r, 80))
    expect(screen.getByTestId('live-text').textContent).toContain('token header')
  })

  // A reply is drawn the same way while it streams and once it is stored.
  it('draws a stored reply as one document: one list, numbered citations in place', async () => {
    const server = fakeServer()
    mockedFetch.mockImplementation(server.handle as typeof apiFetch)
    server.seed('Refunds', [
        done(1, 'user', 'How are refunds reconciled?'),
        done(
          2,
          'assistant',
          'x',
          reply({
            sections: [
              { text: 'Refunds are reconciled nightly:', citations: [claimCitation] },
              { text: '- the bank file is read', citations: [claimCitation] },
              { text: '- mismatches go to finance', citations: [sourceCitation] },
            ],
            thinking: 'The runbook answers this; memory has it too.',
          }),
        ),
    ])
    sessionStorage.setItem('korestra.chat.active.p1', 's1')
    render(<AskPanel pollMs={20} />)
    const msg = await screen.findByTestId('assistant-message')
    const lists = msg.querySelectorAll('.msg-body ul')
    expect(lists).toHaveLength(1)
    expect(lists[0].querySelectorAll('li')).toHaveLength(2)
    expect(lists[0].querySelectorAll('li')[1].querySelector('button.cite')?.textContent).toBe('2')
    // What the model thought, collapsed until opened.
    const panel = screen.getByTestId('thinking-panel') as HTMLDetailsElement
    expect(panel.open).toBe(false)
    expect(panel.textContent).toContain('The runbook answers this')
  })

  it('streams thinking into its own panel, and draws citation marks as numbers while writing', async () => {
    const server = fakeServer()
    let push: (chunk: string) => void = () => {}
    const events = new ReadableStream<Uint8Array>({
      start(controller) {
        const enc = new TextEncoder()
        push = (chunk) => controller.enqueue(enc.encode(chunk))
      },
    })
    mockedFetch.mockImplementation(((path: string, init?: RequestInit) =>
      path.endsWith('/events')
        ? Promise.resolve(new Response(events, { status: 200, headers: { 'content-type': 'text/event-stream' } }))
        : server.handle(path, init)) as typeof apiFetch)
    render(<AskPanel pollMs={20} />)
    await screen.findByText('Your chats will appear here.')
    type('Which header carries the JWT?')
    await waitFor(() => expect(screen.getByTestId('thinking')).toBeTruthy())

    push('event: thinking\ndata: {"delta":"Memory should have the header. "}\n\n')
    push('event: thinking\ndata: {"delta":"Search it."}\n\n')
    const panel = (await screen.findByTestId('thinking-panel')) as HTMLDetailsElement
    await waitFor(() => expect(panel.textContent).toContain('Memory should have the header. Search it.'))
    expect(panel.open).toBe(true)

    push('event: text\ndata: {"delta":"Clients send it in `token` [M1]. Web clients use a cookie [S2], "}\n\n')
    push('event: text\ndata: {"delta":"which expires [M1].\\n\\nFollow-up:\\n- How long do tokens last?"}\n\n')
    await waitFor(() => expect(screen.getByTestId('live-text').textContent).toContain('which expires'))
    const live = screen.getByTestId('live-text')
    expect(live.textContent).not.toContain('[M1]')
    expect([...live.querySelectorAll('.cite')].map((c) => c.textContent)).toEqual(['1', '2', '1'])
    expect(live.textContent).not.toContain('Follow-up')
    expect(screen.getByRole('button', { name: /How long do tokens last/ })).toBeTruthy()
    // Once the answer is being written, the thinking folds away.
    await waitFor(() => expect((screen.getByTestId('thinking-panel') as HTMLDetailsElement).open).toBe(false))
  })
  it('/compact compacts the chat instead of asking a question, and shows the summary in its place', async () => {
    const server = fakeServer()
    server.seed('Header', [
      done(1, 'user', 'Which header carries the JWT?'),
      done(2, 'assistant', 'The token header.', reply()),
    ])
    render(<AskPanel pollMs={20} />)
    fireEvent.click(await screen.findByText('Header'))
    await screen.findByText('Which header carries the JWT?')

    type('/compact keep the header decision')
    await waitFor(() =>
      expect(server.calls.some((c) => c.method === 'POST' && c.path.endsWith('/chats/s1/compact'))).toBe(true),
    )
    const posted = server.calls.find((c) => c.path.endsWith('/compact'))!
    expect(posted.body!.focus).toBe('keep the header decision')
    expect(
      server.calls.some((c) => c.path.endsWith('/messages')),
      'the command is not sent as a question',
    ).toBe(false)
    expect((screen.getByLabelText('Message') as HTMLTextAreaElement).value).toBe('')
    expect(screen.getAllByTestId('user-message')).toHaveLength(1)

    // Pending: the page says what is going on, and Stop is offered.
    expect((await screen.findByTestId('compacting')).textContent).toContain('Compacting the conversation')
    expect(screen.getByRole('button', { name: 'Stop' })).toBeTruthy()

    server.finishCompact('s1', '## What the person is doing\n- Finding the JWT header. SUMMARY-MARKER')
    const note = await screen.findByTestId('compacted')
    expect(note.textContent).toContain('Conversation compacted')
    expect(note.textContent).toContain('no longer sent')
    expect(note.textContent).toContain('SUMMARY-MARKER')
    // The older messages stay, marked as not sent.
    const older = screen.getByText('Which header carries the JWT?').closest('[data-testid="user-message"]')!
    expect(older.getAttribute('data-compacted')).toBe('true')
    // Follow-up chips are not offered on a compaction.
    expect(within(note).queryByRole('button', { name: /↳/ })).toBeNull()

    // The chat goes on: a question after it is an ordinary question.
    type('And how long does a token live?')
    await waitFor(() => expect(server.calls.some((c) => c.path.endsWith('/messages'))).toBe(true))
    expect(server.calls.find((c) => c.path.endsWith('/messages'))!.body!.message).toBe(
      'And how long does a token live?',
    )
  })

  it('/compact in a new chat says there is nothing to compact, without any request', async () => {
    const server = fakeServer()
    render(<AskPanel pollMs={20} />)
    await screen.findByText('Your chats will appear here.')
    type('/compact')
    expect((await screen.findByTestId('ask-error')).textContent).toContain('Nothing to compact yet')
    expect(server.calls.some((c) => c.method === 'POST')).toBe(false)
  })

  it('/compact shows the server\'s reason when it refuses', async () => {
    const server = fakeServer()
    // A chat whose question was never answered.
    server.seed('Header', [done(1, 'user', 'Which header?')])
    render(<AskPanel pollMs={20} />)
    fireEvent.click(await screen.findByText('Header'))
    await screen.findByText('Which header?')
    type('/compact')
    expect((await screen.findByTestId('ask-error')).textContent).toContain(
      'nothing was said since the last compaction',
    )
    // The command stays in the box, nothing is lost.
    expect((screen.getByLabelText('Message') as HTMLTextAreaElement).value).toBe('/compact')
  })

  it('a stopped or failed compaction is shown as such and the chat is unchanged', async () => {
    const server = fakeServer()
    server.seed('Header', [
      done(1, 'user', 'Which header?'),
      done(2, 'assistant', 'The token header.', reply()),
      {
        seq: 3,
        role: 'assistant',
        kind: 'compact',
        status: 'failed',
        text: 'The conversation could not be compacted: the model wrote no summary. Nothing changed; try again.',
        reply: null,
        created_at: new Date().toISOString(),
      },
    ])
    render(<AskPanel pollMs={20} />)
    fireEvent.click(await screen.findByText('Header'))
    const note = await screen.findByTestId('compact-failed')
    expect(note.textContent).toContain('Nothing changed')
    expect(screen.queryByTestId('compacted')).toBeNull()
    // Nothing before a failed compaction is marked as not sent.
    expect(screen.getByText('Which header?').closest('[data-testid="user-message"]')!.getAttribute('data-compacted')).toBeNull()
  })
})
