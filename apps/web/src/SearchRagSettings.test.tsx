// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { render, screen, waitFor, fireEvent } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import SearchRagSettings from './SearchRagSettings'
import './one-project'

function renderRag(project = 'p-1') {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(
    <QueryClientProvider client={client}>
      <SearchRagSettings project={project} />
    </QueryClientProvider>,
  )
}

const BASE_SETTINGS = {
  project_id: 'p-1',
  source: 'local_project',
  editable: true,
  settings: [
    {
      name: 'RAG_EMBEDDING_CREDENTIAL_SOURCE',
      scope: 'project',
      secret: false,
      kind: { type: 'choice', choices: ['existing', 'openai', 'bedrock', 'local'] },
      group: 'Search and RAG',
      label: 'Embedding credentials',
      help: 'Choose existing or separate credentials.',
      set: false,
      value: null,
    },
    {
      name: 'RAG_EMBEDDING_MODEL',
      scope: 'project',
      secret: false,
      kind: { type: 'text' },
      group: 'Search and RAG',
      label: 'Embedding model',
      help: 'Embedding model id.',
      set: true,
      value: 'text-embedding-3-small',
    },
    {
      name: 'RAG_EMBEDDING_BASE_URL',
      scope: 'project',
      secret: false,
      kind: { type: 'url' },
      group: 'Search and RAG',
      label: 'Embedding base URL',
      help: '',
      set: false,
      value: null,
    },
    {
      name: 'RAG_EMBEDDING_API_KEY',
      scope: 'project',
      secret: true,
      kind: { type: 'text' },
      group: 'Search and RAG',
      label: 'Embedding API key',
      help: '',
      set: false,
      value: null,
    },
    {
      name: 'RAG_EMBEDDING_BEDROCK_API_KEY',
      scope: 'project',
      secret: true,
      kind: { type: 'text' },
      group: 'Search and RAG',
      label: 'Embedding Bedrock API key',
      help: '',
      set: false,
      value: null,
    },
    {
      name: 'RAG_EMBEDDING_AWS_REGION',
      scope: 'project',
      secret: false,
      kind: { type: 'text' },
      group: 'Search and RAG',
      label: 'Embedding AWS region',
      help: '',
      set: false,
      value: null,
    },
    {
      name: 'RAG_EMBEDDING_DIMENSIONS',
      scope: 'project',
      secret: false,
      kind: { type: 'number', min: 64, max: 4096 },
      group: 'Search and RAG',
      label: 'Embedding dimensions',
      help: '',
      set: false,
      value: null,
    },
  ],
}

describe('SearchRagSettings', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.setItem('korestra.session', 'test-session')
  })

  it('lists only embedding models and converts Raw text to Hybrid RAG with lock banner', async () => {
    let ragState = {
      project_id: 'p-1',
      mode: 'raw',
      status: 'idle',
      target_mode: null as string | null,
      converting: false,
      scheduled_runs_locked: false,
      lock_reason: null as string | null,
      embedding_model: null as string | null,
      embedding_provider: null as string | null,
      embedding_dim: null as number | null,
      total_items: 0,
      processed_items: 0,
      embedded_items: 0,
      failed_items: 0,
      detail: '',
      error: null,
      counts: { reference_embeddings: 0, claim_embeddings: 0, total_references: 4, total_claims: 2 },
      config: {
        ready: true,
        credential_source: 'existing',
        provider: 'openai',
        model: 'text-embedding-3-small',
      },
      needs_reindex: false,
      jobs: [],
    }

    const convertCalls: Array<Record<string, unknown>> = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string, init?: RequestInit) => {
        const u = String(url)
        if (u === '/api/v1/projects/p-1/settings') {
          return new Response(JSON.stringify(BASE_SETTINGS), {
            status: 200,
            headers: { 'content-type': 'application/json' },
          })
        }
        if (u === '/api/v1/projects/p-1/rag') {
          return new Response(JSON.stringify(ragState), {
            status: 200,
            headers: { 'content-type': 'application/json' },
          })
        }
        if (u === '/api/v1/projects/p-1/rag/models') {
          return new Response(
            JSON.stringify({
              ok: true,
              provider: 'openai',
              credential_source: 'existing',
              model: 'text-embedding-3-small',
              model_listed: true,
              models: [
                { id: 'text-embedding-3-small', label: 'Text Embedding 3 Small', efforts: [] },
                { id: 'text-embedding-3-large', label: 'Text Embedding 3 Large', efforts: [] },
              ],
            }),
            { status: 200, headers: { 'content-type': 'application/json' } },
          )
        }
        if (u === '/api/v1/projects/p-1/rag/convert' && init?.method === 'POST') {
          const body = JSON.parse(init.body as string)
          convertCalls.push(body)
          ragState = {
            ...ragState,
            status: 'converting_to_rag',
            target_mode: 'rag',
            converting: true,
            scheduled_runs_locked: true,
            lock_reason: 'Converting from raw text to Hybrid RAG — scheduled agent runs are locked.',
            total_items: 6,
            processed_items: 2,
            detail: 'Embedding references (2/6)…',
          }
          return new Response(
            JSON.stringify({ job_id: 'j-1', status: 'converting_to_rag', scheduled_runs_locked: true }),
            { status: 202, headers: { 'content-type': 'application/json' } },
          )
        }
        return new Response('Not found', { status: 404 })
      }),
    )

    renderRag()
    await waitFor(() => expect(screen.getByTestId('rag-mode-badge').textContent).toBe('Raw text'))
    await waitFor(() =>
      expect(screen.getByTestId('rag-model-test-result').textContent).toContain('2 embedding models from openai'),
    )

    fireEvent.click(screen.getByTestId('convert-to-rag'))
    await waitFor(() => expect(convertCalls).toEqual([{ target_mode: 'rag' }]))
    await waitFor(() => expect(screen.getByTestId('rag-lock-banner')).toBeTruthy())
    expect(screen.getByTestId('rag-conversion-progress').textContent).toContain('Embedding references (2/6)')
  })

  it('shows separate Bedrock credential inputs when selected', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string) => {
        const u = String(url)
        if (u === '/api/v1/projects/p-1/settings') {
          return new Response(JSON.stringify(BASE_SETTINGS), {
            status: 200,
            headers: { 'content-type': 'application/json' },
          })
        }
        if (u === '/api/v1/projects/p-1/rag') {
          return new Response(
            JSON.stringify({
              project_id: 'p-1',
              mode: 'rag',
              status: 'idle',
              target_mode: 'rag',
              converting: false,
              scheduled_runs_locked: false,
              lock_reason: null,
              embedding_model: 'amazon.titan-embed-text-v2:0',
              embedding_provider: 'bedrock',
              embedding_dim: 1024,
              total_items: 5,
              processed_items: 5,
              embedded_items: 5,
              failed_items: 0,
              detail: 'Hybrid RAG active',
              error: null,
              counts: { reference_embeddings: 3, claim_embeddings: 2, total_references: 3, total_claims: 2 },
              config: { ready: true, credential_source: 'bedrock', provider: 'bedrock', model: 'amazon.titan-embed-text-v2:0' },
              needs_reindex: false,
              jobs: [],
            }),
            { status: 200, headers: { 'content-type': 'application/json' } },
          )
        }
        if (u === '/api/v1/projects/p-1/rag/models') {
          return new Response(
            JSON.stringify({
              ok: true,
              provider: 'bedrock',
              credential_source: 'bedrock',
              model: 'amazon.titan-embed-text-v2:0',
              model_listed: true,
              models: [{ id: 'amazon.titan-embed-text-v2:0', label: 'Titan Text Embeddings V2 (Amazon)', efforts: [] }],
            }),
            { status: 200, headers: { 'content-type': 'application/json' } },
          )
        }
        return new Response('Not found', { status: 404 })
      }),
    )

    renderRag()
    await waitFor(() => expect(screen.getByTestId('rag-mode-badge').textContent).toBe('Hybrid RAG active'))
    expect(screen.getByTestId('convert-to-raw')).toBeTruthy()

    fireEvent.click(screen.getByLabelText(/Separate Amazon Bedrock API key/i))
    expect(screen.getByTestId('setting-RAG_EMBEDDING_BEDROCK_API_KEY')).toBeTruthy()
    expect(screen.getByTestId('setting-RAG_EMBEDDING_AWS_REGION')).toBeTruthy()
  })
})
