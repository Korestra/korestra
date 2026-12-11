// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { SettingsForm } from './ProjectSettings'
// The installation's one project, after the mocks.
import './one-project'

// The model is chosen provider
// first, only that provider's fields follow, the rest is under Advanced, and
// the screen says which model is in use.

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } })
}

function wrap(ui: React.ReactNode) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(<QueryClientProvider client={client}>{ui}</QueryClientProvider>)
}

const s = (name: string, over: Record<string, unknown> = {}) => ({
  name,
  scope: 'project',
  secret: false,
  kind: { type: 'text' },
  group: 'Model',
  label: name,
  help: '',
  set: false,
  value: null,
  ...over,
})

const MODEL_SETTINGS = [
  s('LLM_PROVIDER', { kind: { type: 'choice', choices: ['openai', 'bedrock'] }, set: true, value: 'openai' }),
  s('LLM_BASE_URL', { set: true, value: 'https://gateway.example/v1' }),
  s('LLM_API_KEY', { secret: true, set: true, value: '••••••••' }),
  s('AWS_BEARER_TOKEN_BEDROCK', { secret: true }),
  s('AWS_REGION'),
  s('BEDROCK_ENDPOINT'),
  s('KORESTRA_LOCAL_MODEL_URL'),
  s('KORESTRA_LOCAL_MODEL_ID'),
  s('LLM_MODEL', { label: 'Model', set: true, value: 'model-a' }),
  s('LLM_REASONING_EFFORT', { label: 'Reasoning effort', kind: { type: 'choice', choices: ['none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'] } }),
  s('LLM_CHAT_MODEL'),
  s('LLM_MAX_OUTPUT_TOKENS', { kind: { type: 'number', min: 256, max: 1000000 } }),
  s('LLM_CONTEXT_TOKENS', { kind: { type: 'number', min: 1000, max: 10000000 } }),
  s('LLM_PRICE_INPUT_PER_MTOK', { group: 'Model prices' }),
  s('KORESTRA_AUTO_APPROVE', { group: 'Agent and chat', kind: { type: 'switch' } }),
  s('KORESTRA_AGENT_MAX_STEPS', { group: 'Agent and chat', kind: { type: 'number', min: 1, max: 1000 } }),
]

function stub(effective: Record<string, unknown>, puts: unknown[], posts: string[] = [], settings = MODEL_SETTINGS) {
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      if (init?.method === 'PUT') {
        puts.push(JSON.parse(String(init.body)))
        return json({ changed: [] })
      }
      if (url.includes('/model/test')) {
        posts.push(url)
        return json({
          ok: true,
          provider: 'openai',
          model: 'model-a',
          model_label: 'Acme: Model A',
          model_listed: true,
          models: [
            {
              id: 'model-a',
              label: 'Acme: Model A',
              context_tokens: 500000,
              max_output_tokens: 450000,
              efforts: ['low', 'medium', 'high'],
              prices: { input: 3, output: 15, cache_read: null, cache_write: null },
            },
            { id: 'model-b', label: 'Acme: Model B', context_tokens: 32768, efforts: [] },
          ],
        })
      }
      return json({ project_id: 'p1', source: 'project', editable: true, settings, effective })
    }),
  )
}

const advancedOf = (el: HTMLElement) => el.closest('details')

describe('the model is chosen provider first', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.clear()
  })

  it('shows only the chosen provider’s fields, folds the rest, and says what is in use', async () => {
    const puts: unknown[] = []
    stub({ configured: true, from: 'project', provider: 'openai', model: 'model-a', chat_model: 'model-a' }, puts)
    wrap(<SettingsForm project="p1" section="model" />)
    await waitFor(() => expect(screen.getByTestId('model-source')).toBeTruthy())
    // A name, not an id.
    expect(screen.getByTestId('model-in-use').textContent).toContain('Model A')
    expect(screen.getByTestId('model-in-use').textContent).toContain('this project')
    // OpenAI-compatible: its URL and key; nothing of Bedrock or a local endpoint.
    expect(screen.getByTestId('setting-LLM_BASE_URL')).toBeTruthy()
    expect(screen.getByTestId('setting-LLM_API_KEY')).toBeTruthy()
    expect(screen.queryByTestId('setting-AWS_BEARER_TOKEN_BEDROCK')).toBeNull()
    expect(screen.queryByTestId('setting-KORESTRA_LOCAL_MODEL_URL')).toBeNull()
    expect(screen.queryByTestId('setting-BEDROCK_ENDPOINT')).toBeNull()
    // The provider is the choice above, not a field of its own.
    expect(screen.queryByTestId('setting-LLM_PROVIDER')).toBeNull()
    // Windows and prices are under a folded Advanced.
    const adv = advancedOf(screen.getByTestId('setting-LLM_CONTEXT_TOKENS'))
    expect(adv).toBeTruthy()
    expect(adv!.open).toBe(false)
    expect(advancedOf(screen.getByTestId('setting-LLM_PRICE_INPUT_PER_MTOK'))).toBe(adv)
    // Agent settings are another tab.
    expect(screen.queryByTestId('setting-KORESTRA_AUTO_APPROVE')).toBeNull()

    // Bedrock: its key and region; the OpenAI fields go.
    fireEvent.click(within(screen.getByTestId('model-source')).getByLabelText(/Amazon Bedrock/))
    expect(screen.getByTestId('setting-AWS_BEARER_TOKEN_BEDROCK')).toBeTruthy()
    expect(screen.getByTestId('setting-AWS_REGION')).toBeTruthy()
    expect(screen.queryByTestId('setting-LLM_BASE_URL')).toBeNull()
    fireEvent.click(screen.getByTestId('save-settings'))
    await waitFor(() => expect(puts).toHaveLength(1))
    expect(puts[0]).toEqual({ settings: { LLM_PROVIDER: 'bedrock' } })
  })

  it('choosing the organization’s model removes the project’s own endpoint on save', async () => {
    const puts: unknown[] = []
    stub({ configured: true, from: 'project', provider: 'openai', model: 'model-a' }, puts)
    wrap(<SettingsForm project="p1" section="model" />)
    await waitFor(() => expect(screen.getByTestId('model-source')).toBeTruthy())
    fireEvent.click(within(screen.getByTestId('model-source')).getByLabelText(/organization’s model/))
    expect(screen.queryByTestId('setting-LLM_API_KEY')).toBeNull()
    expect(screen.getByTestId('model-source-note').textContent).toContain('removes this project’s own')
    fireEvent.click(screen.getByTestId('save-settings'))
    await waitFor(() => expect(puts).toHaveLength(1))
    expect(puts[0]).toEqual({ settings: { LLM_PROVIDER: null, LLM_BASE_URL: null, LLM_API_KEY: null } })
  })

  // Found in a browser pass: with a saved endpoint and key but no
  // model yet, the list a model is chosen from was never read.
  it('reads the provider’s list as soon as an endpoint is saved, before a model is chosen', async () => {
    const posts: string[] = []
    const noModel = MODEL_SETTINGS.map((x) => (x.name === 'LLM_MODEL' ? { ...x, set: false, value: null } : x))
    stub({ configured: false, from: 'none' }, [], posts, noModel)
    wrap(<SettingsForm project="p1" section="model" />)
    await waitFor(() => expect(screen.getByTestId('model-test-result').textContent).toContain('2 models'))
    expect(posts[0]).toContain('/api/v1/projects/p1/model/test')
  })

  it('picks the model by name from the provider’s list, and shows what the provider says', async () => {
    const posts: string[] = []
    const puts: unknown[] = []
    stub({ configured: true, from: 'project', provider: 'openai', model: 'model-a' }, puts, posts)
    wrap(<SettingsForm project="p1" section="model" />)
    // The list is read by itself, no button to press.
    await waitFor(() => expect(screen.getByTestId('model-test-result').textContent).toContain('2 models'))
    expect(posts[0]).toContain('/api/v1/projects/p1/model/test')
    // Names, not ids, outside the picker.
    expect(screen.getByTestId('model-in-use').textContent).toContain('Acme: Model A')
    expect(screen.getByTestId('model-in-use').textContent).not.toContain('model-a')
    const picker = within(screen.getByTestId('setting-LLM_MODEL')).getByRole('button', { name: 'Model' })
    expect(picker.textContent).toContain('Acme: Model A')
    expect(picker.textContent).toContain('500K tokens')
    // Context window, the most it writes and prices come from the provider.
    const ctx = within(screen.getByTestId('setting-LLM_CONTEXT_TOKENS')).getByRole('spinbutton') as HTMLInputElement
    expect(ctx.placeholder).toBe('500,000 (the provider’s)')
    const out = within(screen.getByTestId('setting-LLM_MAX_OUTPUT_TOKENS')).getByRole('spinbutton') as HTMLInputElement
    expect(out.placeholder).toContain('up to 450,000')
    const price = within(screen.getByTestId('setting-LLM_PRICE_INPUT_PER_MTOK')).getByRole('textbox') as HTMLInputElement
    expect(price.placeholder).toBe('$3.00 (the provider’s)')
    // Its efforts, as the provider lists them.
    const effort = within(screen.getByTestId('setting-LLM_REASONING_EFFORT')).getByRole('combobox') as HTMLSelectElement
    expect(Array.from(effort.options).map((o) => o.value)).toEqual(['', 'low', 'medium', 'high'])
    // Pick another by name: a model without reasoning has no effort to choose.
    fireEvent.click(picker)
    const list = screen.getByRole('listbox', { name: 'Models' })
    fireEvent.mouseDown(within(list).getByRole('option', { name: /Acme: Model B/ }))
    expect(screen.getByTestId('no-effort').textContent).toContain('Acme: Model B')
    fireEvent.click(screen.getByTestId('save-settings'))
    await waitFor(() => expect(puts).toHaveLength(1))
    expect(puts[0]).toEqual({ settings: { LLM_MODEL: 'model-b' } })
  })

  it('says plainly when no model is in use', async () => {
    stub({ configured: false, from: 'none' }, [])
    wrap(<SettingsForm project="p1" section="model" />)
    await waitFor(() => expect(screen.getByTestId('model-in-use')).toBeTruthy())
    expect(screen.getByTestId('model-in-use').textContent).toContain('No model is in use')
  })
})

describe('agent settings', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.clear()
  })

  it('shows the decisions and folds the numbers', async () => {
    stub({ configured: true, from: 'project' }, [])
    wrap(<SettingsForm project="p1" section="agent" />)
    await waitFor(() => expect(screen.getByTestId('setting-KORESTRA_AUTO_APPROVE')).toBeTruthy())
    expect(advancedOf(screen.getByTestId('setting-KORESTRA_AUTO_APPROVE'))).toBeNull()
    const adv = advancedOf(screen.getByTestId('setting-KORESTRA_AGENT_MAX_STEPS'))
    expect(adv).toBeTruthy()
    expect(adv!.open).toBe(false)
    expect(screen.queryByTestId('setting-LLM_MODEL')).toBeNull()
  })
})
