// SPDX-License-Identifier: Apache-2.0
import { useEffect, useState } from 'react'
import { apiFetch } from './session'

/** Review-by dates that Ask shows once they are past. */
export function FreshnessBanner({ projectId }: { projectId: string }) {
  const [due, setDue] = useState<string[]>([])
  useEffect(() => {
    let live = true
    apiFetch(`/api/v1/projects/${projectId}/freshness`)
      .then(async (res) => {
        if (!res?.ok || !live) return
        const body = (await res.json()) as { due: string[] }
        setDue(body.due ?? [])
      })
      .catch(() => {})
    return () => {
      live = false
    }
  }, [projectId])
  if (due.length === 0) return null
  return (
    <div className="notice" role="status" data-testid="review-due">
      <strong>Review due. </strong>
      {due.join(' ')}
    </div>
  )
}

export function FreshnessEditor({ projectId }: { projectId: string }) {
  const [heading, setHeading] = useState('How the work is done')
  const [date, setDate] = useState('')
  const [message, setMessage] = useState<string | null>(null)
  async function save() {
    setMessage(null)
    try {
      const res = await apiFetch(`/api/v1/projects/${projectId}/freshness`, {
        method: 'PUT',
        body: JSON.stringify({ heading, review_by: date }),
      })
      const body = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(body.detail ?? 'could not save the date')
      setMessage('Saved. Ask shows this section once the date is past.')
    } catch (e) {
      setMessage(e instanceof Error ? e.message : String(e))
    }
  }
  return (
    <section className="card" aria-label="Review by">
      <div className="card-header">
        <h3 className="card-title">Review by</h3>
      </div>
      <div className="card-body stack">
        <p className="muted small">An optional date for a memory section. Ask mentions it after that date.</p>
        <label className="field">
          <span className="label">Section</span>
          <input className="input" value={heading} onChange={(e) => setHeading(e.target.value)} />
        </label>
        <label className="field">
          <span className="label">Review by</span>
          <input className="input" type="date" value={date} onChange={(e) => setDate(e.target.value)} />
        </label>
        <button type="button" className="btn btn-sm" disabled={!date} onClick={() => void save()}>
          Save date
        </button>
        {message && <p className="muted small">{message}</p>}
      </div>
    </section>
  )
}
