// SPDX-License-Identifier: Apache-2.0
import { useEffect, useState } from 'react'
import { apiFetch } from './session'

interface Loop {
  id: string
  text: string
  citations: string[]
  proposed_by: string
}

/** Promises and unanswered questions beside memory. */
export default function OpenLoops({ projectId, canDismiss = true }: { projectId: string; canDismiss?: boolean }) {
  const [loops, setLoops] = useState<Loop[]>([])
  async function load() {
    const res = await apiFetch(`/api/v1/projects/${projectId}/loops`)
    if (!res?.ok) return
    const body = (await res.json()) as { loops: Loop[] }
    setLoops(body.loops ?? [])
  }
  useEffect(() => {
    let live = true
    apiFetch(`/api/v1/projects/${projectId}/loops`)
      .then(async (res) => {
        if (!res?.ok || !live) return
        const body = (await res.json()) as { loops: Loop[] }
        setLoops(body.loops ?? [])
      })
      .catch(() => {})
    return () => {
      live = false
    }
  }, [projectId])
  return (
    <section className="card" aria-label="Open loops">
      <div className="card-header">
        <h3 className="card-title">Open loops</h3>
      </div>
      <div className="card-body">
        <p className="muted small">Promises and unanswered questions. They stay beside memory, not inside it.</p>
        {loops.length === 0 ? (
          <p className="empty">No open loops. The project agent can propose one from a source it reads.</p>
        ) : (
          <ul className="plain-list">
            {loops.map((loop) => (
              <li key={loop.id}>
                <p>{loop.text}</p>
                <p className="muted small">
                  {(loop.citations ?? []).join(', ')} · {loop.proposed_by === 'agent' ? 'proposed by the agent' : 'added by you'}
                </p>
                {canDismiss && (
                  <button
                    type="button"
                    className="btn btn-ghost btn-sm"
                    onClick={() => {
                      void apiFetch(`/api/v1/projects/${projectId}/loops/${loop.id}/dismiss`, {
                        method: 'POST',
                        body: '{}',
                      }).then(() => load())
                    }}
                  >
                    Dismiss
                  </button>
                )}
              </li>
            ))}
          </ul>
        )}
      </div>
    </section>
  )
}
