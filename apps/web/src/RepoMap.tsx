// SPDX-License-Identifier: Apache-2.0
import { useEffect, useState } from 'react'
import { apiFetch } from './session'

interface Line {
  kind: string
  name: string
  path: string
}

/** Services, manifests and OpenAPI documents the agent has kept. */
export default function RepoMap({ projectId }: { projectId: string }) {
  const [lines, setLines] = useState<Line[] | null>(null)
  useEffect(() => {
    let live = true
    apiFetch(`/api/v1/projects/${projectId}/repo-map`)
      .then(async (res) => {
        if (!res?.ok || !live) {
          if (live) setLines([])
          return
        }
        const body = (await res.json()) as { lines: Line[] }
        setLines(body.lines ?? [])
      })
      .catch(() => live && setLines([]))
    return () => {
      live = false
    }
  }, [projectId])
  // Shown only when it has something.
  if (lines !== null && lines.length === 0) return null
  return (
    <section className="card" aria-label="Repo map">
      <div className="card-header">
        <h3 className="card-title">Repo map</h3>
      </div>
      <div className="card-body">
        <p className="muted small">
          Rebuilt from what the agent kept: manifests, services and OpenAPI documents. Each line cites its file.
          Project memory stays the prose.
        </p>
        {lines === null ? (
          <p className="muted small">Rebuilding…</p>
        ) : (
          <ul className="plain-list">
            {lines.map((line) => (
              <li key={line.path}>
                <strong>{line.name}</strong> <span className="pill">{line.kind}</span>
                <div className="muted small">{line.path}</div>
              </li>
            ))}
          </ul>
        )}
      </div>
    </section>
  )
}
