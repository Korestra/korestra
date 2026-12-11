// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { render, screen, waitFor, fireEvent } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { UploadsPanel } from './Uploads'
import type { UploadReceipt } from './types'
// The installation's one project, after the mocks.
import './one-project'

function renderUploads() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(
    <QueryClientProvider client={client}>
      <UploadsPanel projectId="proj-1" />
    </QueryClientProvider>,
  )
}

function receipt(over: Partial<UploadReceipt> = {}): UploadReceipt {
  return {
    id: 'up-1',
    tenant_id: 't-1',
    project_id: 'proj-1',
    source_label: 'standup.vtt',
    declared_media_type: 'text/vtt',
    detected_format: 'transcript_vtt',
    raw_sha256: 'a'.repeat(64),
    raw_len: 128,
    object_ref: `korestra-obj://sha256/${'a'.repeat(64)}`,
    normalized_sha256: 'b'.repeat(64),
    normalized_chars: 40,
    segment_count: 2,
    active_content_stripped: false,
    uncertain: true,
    uncertainty_reason: 'transcript carries no source confidence signal',
    decoded_encoding: 'utf-8',
    observed_time: new Date().toISOString(),
    event_time: null,
    ...over,
  }
}

describe('UploadsPanel', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.setItem('korestra.session', 'test-session')
  })

  it('uploads a transcript and shows exact-evidence provenance with uncertainty label', async () => {
    let uploads: UploadReceipt[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string, init?: RequestInit) => {
        const u = String(url)
        if (u.endsWith('/uploads') && !init?.method) {
          return new Response(JSON.stringify(uploads), {
            status: 200,
            headers: { 'content-type': 'application/json' },
          })
        }
        if (u.endsWith('/uploads') && init?.method === 'POST') {
          const body = JSON.parse(init.body as string)
          expect(body.filename).toBe('standup.vtt')
          expect(typeof body.content_base64).toBe('string')
          uploads = [receipt()]
          return new Response(JSON.stringify({ receipt: uploads[0] }), {
            status: 201,
            headers: { 'content-type': 'application/json' },
          })
        }
        return new Response('Not found', { status: 404 })
      }),
    )

    renderUploads()
    await waitFor(() => expect(screen.getByTestId('no-uploads')).toBeTruthy())

    const file = new File(['WEBVTT\n\n00:00:01.000 --> 00:00:02.000\n<v A>hi\n'], 'standup.vtt', {
      type: 'text/vtt',
    })
    fireEvent.change(screen.getByTestId('upload-file-input'), { target: { files: [file] } })

    await waitFor(() => expect(screen.getByTestId('upload-up-1')).toBeTruthy())
    expect(screen.getByTestId('uncertain-up-1').textContent).toContain('uncertain')
    expect(screen.getByTestId('upload-up-1').textContent).toContain('transcript vtt')
    expect(screen.getByTestId('upload-up-1').textContent).toContain('2 parts')
  })

  it('shows an honest error when the server refuses an upload (no fake success)', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string, init?: RequestInit) => {
        const u = String(url)
        if (u.endsWith('/uploads') && !init?.method) {
          return new Response(JSON.stringify([]), {
            status: 200,
            headers: { 'content-type': 'application/json' },
          })
        }
        if (u.endsWith('/uploads') && init?.method === 'POST') {
          return new Response(
            JSON.stringify({ error: 'archive/compressed container is not accepted' }),
            { status: 422, headers: { 'content-type': 'application/json' } },
          )
        }
        return new Response('Not found', { status: 404 })
      }),
    )

    renderUploads()
    await waitFor(() => expect(screen.getByTestId('no-uploads')).toBeTruthy())
    const file = new File(['PK\x03\x04junk'], 'evil.zip', { type: 'application/zip' })
    fireEvent.change(screen.getByTestId('upload-file-input'), { target: { files: [file] } })

    await waitFor(() => expect(screen.getByTestId('upload-error')).toBeTruthy())
    expect(screen.getByTestId('upload-error').textContent).toContain('not accepted')
  })

  it('takes documents, and labels a scan with no text', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () =>
        new Response(
          JSON.stringify([
            receipt({
              id: 'up-scan',
              source_label: 'scan.pdf',
              detected_format: 'pdf',
              segment_count: 0,
              normalized_chars: 0,
              uncertain: true,
              uncertainty_reason: 'no text extracted: scanned PDF: no text layer',
            }),
          ]),
        ),
      ),
    )
    renderUploads()
    const input = screen.getByTestId('upload-file-input') as HTMLInputElement
    for (const ext of ['.pdf', '.docx', '.xlsx', '.pptx', '.odt', '.png']) expect(input.accept).toContain(ext)
    expect(screen.getByTestId('upload-dropzone').textContent).toContain('PDF')
    const badge = await screen.findByTestId('no-text-up-scan')
    expect(badge.textContent).toBe('no text extracted')
  })

  it('reads a file with no text again, and says why when there is still none', async () => {
    const scan = receipt({
      id: 'up-scan',
      source_label: 'scan.pdf',
      detected_format: 'pdf',
      segment_count: 0,
      normalized_chars: 0,
      uncertain: true,
      uncertainty_reason: 'no text extracted: no reader is configured for this file (set KORESTRA_OCR_COMMAND …)',
    })
    let uploads: UploadReceipt[] = [scan, receipt({ id: 'up-text' })]
    let calls = 0
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string, init?: RequestInit) => {
        const u = String(url)
        if (u.endsWith('/uploads') && !init?.method) return new Response(JSON.stringify(uploads))
        if (u.endsWith('/uploads/up-scan/read-again') && init?.method === 'POST') {
          calls += 1
          if (calls === 1)
            return new Response(
              JSON.stringify({ error: 'still_no_text', detail: 'no text extracted: no reader is configured (set KORESTRA_OCR_COMMAND …)' }),
              { status: 422 },
            )
          const read = { ...scan, normalized_chars: 120, uncertainty_reason: 'OCR text made by the configured reader (uncertain: read from pixels)' }
          uploads = [read, uploads[1]]
          return new Response(JSON.stringify({ receipt: read, revision_recorded: true }))
        }
        return new Response('Not found', { status: 404 })
      }),
    )
    renderUploads()
    const again = await screen.findByTestId('read-again-up-scan')
    // Only a file kept with no text offers it.
    expect(screen.queryByTestId('read-again-up-text')).toBeNull()
    fireEvent.click(again)
    await waitFor(() => expect(screen.getByTestId('verdict-up-scan').textContent).toContain('KORESTRA_OCR_COMMAND'))
    fireEvent.click(screen.getByTestId('read-again-up-scan'))
    await waitFor(() => expect(screen.getByTestId('verdict-up-scan').textContent).toContain('read again'))
    await waitFor(() => expect(screen.queryByTestId('no-text-up-scan')).toBeNull())
    expect(screen.queryByTestId('read-again-up-scan')).toBeNull()
  })

  it('renders active-content-stripped label for sanitized HTML uploads', async () => {
    let uploads: UploadReceipt[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string, init?: RequestInit) => {
        const u = String(url)
        if (u.endsWith('/uploads') && !init?.method) {
          return new Response(JSON.stringify(uploads), {
            status: 200,
            headers: { 'content-type': 'application/json' },
          })
        }
        if (u.endsWith('/uploads') && init?.method === 'POST') {
          uploads = [
            receipt({
              source_label: 'page.html',
              detected_format: 'html',
              uncertain: false,
              uncertainty_reason: null,
              active_content_stripped: true,
              segment_count: 0,
            }),
          ]
          return new Response(JSON.stringify({ receipt: uploads[0] }), {
            status: 201,
            headers: { 'content-type': 'application/json' },
          })
        }
        return new Response('Not found', { status: 404 })
      }),
    )

    renderUploads()
    await waitFor(() => expect(screen.getByTestId('no-uploads')).toBeTruthy())
    const file = new File(['<h1>Hi</h1><script>alert(1)</script>'], 'page.html', {
      type: 'text/html',
    })
    fireEvent.change(screen.getByTestId('upload-file-input'), { target: { files: [file] } })

    await waitFor(() => expect(screen.getByTestId('sanitized-up-1')).toBeTruthy())
    expect(screen.getByTestId('sanitized-up-1').textContent).toContain('active content stripped')
  })
})
