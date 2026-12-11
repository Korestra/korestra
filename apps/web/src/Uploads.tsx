// SPDX-License-Identifier: Apache-2.0
import { useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { apiFetch } from './session'
import type { UploadReceipt } from './types'

// What the chat's file reader reads.
const ACCEPTED = [
  '.txt,.md,.markdown,.html,.htm,.csv,.tsv,.vtt,.srt,.json,.log,.yaml,.yml,.xml',
  '.pdf,.docx,.pptx,.xlsx,.xls,.odt,.ods,.odp',
  '.png,.jpg,.jpeg,.gif,.webp,.bmp,.tiff',
  '.mp3,.m4a,.wav,.ogg,.flac,.mp4,.mov,.webm',
].join(',')

function readFileAsBase64(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader()
    reader.onerror = () => reject(new Error('could not read the selected file'))
    reader.onload = () => {
      const result = String(reader.result ?? '')
      const comma = result.indexOf(',')
      resolve(comma >= 0 ? result.slice(comma + 1) : result)
    }
    reader.readAsDataURL(file)
  })
}

function formatLabel(format: string): string {
  return format.replace(/_/g, ' ')
}

function formatBytes(n: number): string {
  if (n < 1024) return `${n} B`
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`
  return `${(n / (1024 * 1024)).toFixed(1)} MB`
}

async function sha256Hex(base64: string): Promise<string | null> {
  // Browser-side re-hash of retrieved bytes; absent in some test environments.
  const subtle = globalThis.crypto?.subtle
  if (!subtle) return null
  const binary = atob(base64)
  const bytes = new Uint8Array(binary.length)
  for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i)
  const digest = await subtle.digest('SHA-256', bytes)
  return Array.from(new Uint8Array(digest))
    .map((b) => b.toString(16).padStart(2, '0'))
    .join('')
}

export function UploadsPanel({ projectId }: { projectId: string }) {
  const queryClient = useQueryClient()
  const inputRef = useRef<HTMLInputElement>(null)
  const [dragOver, setDragOver] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [verdict, setVerdict] = useState<Record<string, string>>({})

  const uploadsQuery = useQuery({
    queryKey: ['uploads', projectId],
    queryFn: async (): Promise<UploadReceipt[]> => {
      const res = await apiFetch(`/api/v1/projects/${projectId}/uploads`)
      if (!res.ok) throw new Error(`failed to load uploads: ${res.status}`)
      const data: unknown = await res.json()
      if (!Array.isArray(data)) throw new Error('upload list payload was not an array')
      return data as UploadReceipt[]
    },
  })

  const uploadMutation = useMutation({
    mutationFn: async (file: File) => {
      setError(null)
      const content_base64 = await readFileAsBase64(file)
      const res = await apiFetch(`/api/v1/projects/${projectId}/uploads`, {
        method: 'POST',
        body: JSON.stringify({
          filename: file.name,
          media_type: file.type || null,
          content_base64,
        }),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.error || `Upload rejected (${res.status})`)
      return data.receipt as UploadReceipt
    },
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ['uploads', projectId] })
    },
    onError: (err: Error) => setError(err.message),
  })

  const verify = async (receipt: UploadReceipt) => {
    setVerdict((v) => ({ ...v, [receipt.id]: 'checking…' }))
    try {
      const res = await apiFetch(
        `/api/v1/projects/${projectId}/uploads/${receipt.id}/content`,
      )
      if (!res.ok) throw new Error(`retrieval failed (${res.status})`)
      const data = await res.json()
      const computed = await sha256Hex(data.content_base64)
      if (computed === null) {
        setVerdict((v) => ({ ...v, [receipt.id]: 'retrieved (hash check unavailable here)' }))
        return
      }
      setVerdict((v) => ({
        ...v,
        [receipt.id]:
          computed === receipt.raw_sha256
            ? 'verified: the stored file is exactly what was uploaded'
            : 'MISMATCH: the stored file differs from what was uploaded',
      }))
    } catch (e) {
      setVerdict((v) => ({ ...v, [receipt.id]: String((e as Error).message) }))
    }
  }

  // A file kept with no text (stored before a reader was configured) is
  // read again from its stored bytes, on request.
  const readAgain = async (receipt: UploadReceipt) => {
    setVerdict((v) => ({ ...v, [receipt.id]: 'reading again…' }))
    try {
      const res = await apiFetch(`/api/v1/projects/${projectId}/uploads/${receipt.id}/read-again`, {
        method: 'POST',
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.detail || data.error || `not read again (${res.status})`)
      setVerdict((v) => ({ ...v, [receipt.id]: 'read again: the agent reads the new text on its next run' }))
      queryClient.invalidateQueries({ queryKey: ['uploads', projectId] })
    } catch (e) {
      setVerdict((v) => ({ ...v, [receipt.id]: `still no text: ${(e as Error).message}` }))
    }
  }

  const pick = () => inputRef.current?.click()

  const onDrop = (e: React.DragEvent) => {
    e.preventDefault()
    setDragOver(false)
    const file = e.dataTransfer.files?.[0]
    if (file) uploadMutation.mutate(file)
  }

  return (
    <div data-testid="uploads-panel">
      <p className="hint" style={{ marginTop: 0 }}>
        Documents and meeting transcripts the agent should read like any source. Kept exactly as uploaded.
      </p>

      {error && (
        <div role="alert" className="alert" data-testid="upload-error">
          {error}
        </div>
      )}

      <div
        className={`dropzone${dragOver ? ' over' : ''}`}
        onDragOver={(e) => {
          e.preventDefault()
          setDragOver(true)
        }}
        onDragLeave={() => setDragOver(false)}
        onDrop={onDrop}
        onClick={pick}
        role="button"
        tabIndex={0}
        onKeyDown={(e) => {
          if (e.key === 'Enter' || e.key === ' ') pick()
        }}
        aria-label="Upload a document or transcript"
        data-testid="upload-dropzone"
      >
        <p className="dz-title">
          {uploadMutation.isPending ? 'Uploading…' : 'Drop a file here, or click to choose'}
        </p>
        <p className="dz-hint">
          Text, Markdown, HTML, CSV and transcripts (VTT, SRT, JSON) up to 8 MB; PDF, Word, PowerPoint, Excel,
          OpenDocument, images and recordings up to the chat file limit (100 MB unless changed). A scan or a
          recording with no text is kept and labelled “no text extracted”. Zip files are not accepted.
        </p>
        <input
          ref={inputRef}
          type="file"
          accept={ACCEPTED}
          className="sr-only"
          data-testid="upload-file-input"
          onChange={(e) => {
            const file = e.target.files?.[0]
            if (file) uploadMutation.mutate(file)
            e.target.value = ''
          }}
        />
      </div>

      <div style={{ marginTop: '1rem' }}>
        {uploadsQuery.isPending && <p className="muted small">Loading uploads…</p>}
        {uploadsQuery.isError && (
          <p role="alert" className="alert" data-testid="uploads-error">
            Could not load uploads for this project.
          </p>
        )}
        {uploadsQuery.data && uploadsQuery.data.length === 0 && (
          <div className="empty" data-testid="no-uploads">
            No uploads yet.
          </div>
        )}
        {uploadsQuery.data?.map((r) => (
          <div key={r.id} className="receipt" data-testid={`upload-${r.id}`}>
            <div className="receipt-head">
              <div className="receipt-title">
                <span>{r.source_label}</span>
                <span className="badge accent">{formatLabel(r.detected_format)}</span>
                {r.uncertain && r.uncertainty_reason?.startsWith('no text extracted') ? (
                  <span className="badge warn" data-testid={`no-text-${r.id}`}>
                    no text extracted
                  </span>
                ) : (
                  r.uncertain && (
                    <span className="badge warn" data-testid={`uncertain-${r.id}`}>
                      uncertain
                    </span>
                  )
                )}
                {r.active_content_stripped && (
                  <span className="badge danger" data-testid={`sanitized-${r.id}`}>
                    active content stripped
                  </span>
                )}
              </div>
              <div className="row" style={{ gap: '0.25rem' }}>
                {r.uncertainty_reason?.startsWith('no text extracted') && (
                  <button
                    className="btn btn-ghost btn-sm"
                    onClick={() => readAgain(r)}
                    data-testid={`read-again-${r.id}`}
                    title="Read the stored file again with the readers configured now"
                  >
                    Read again
                  </button>
                )}
                <button
                  className="btn btn-ghost btn-sm"
                  onClick={() => verify(r)}
                  data-testid={`verify-${r.id}`}
                >
                  Check file
                </button>
              </div>
            </div>
            <div className="faint small" title={`sha256 ${r.raw_sha256}`}>
              {formatBytes(r.raw_len)}
              {r.segment_count > 0 ? ` · ${r.segment_count} parts` : ''}
            </div>
            {r.uncertainty_reason && (
              <p className="hint" style={{ marginBottom: 0 }}>
                Uncertainty: {r.uncertainty_reason}
              </p>
            )}
            {verdict[r.id] && (
              <p
                className={`small ${verdict[r.id].startsWith('verified') ? 'muted' : ''}`}
                data-testid={`verdict-${r.id}`}
                style={{ marginBottom: 0 }}
              >
                {verdict[r.id]}
              </p>
            )}
          </div>
        ))}
      </div>
    </div>
  )
}
