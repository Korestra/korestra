// SPDX-License-Identifier: Apache-2.0
import { useEffect, useState } from 'react'
import { apiFetch } from './session'
import { useSelectedProject } from './ProjectPicker'
import { PRODUCT } from './product'

/** A clipped page, posted with the local session. */
export default function Clip() {
  const project = useSelectedProject()
  const params = new URLSearchParams(window.location.search)
  const url = params.get('url') ?? ''
  const [result, setResult] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)
  const bookmarklet = `javascript:(function(){location.href=${JSON.stringify(
    `${window.location.origin}/clip?url=`,
  )}+encodeURIComponent(location.href);})()`

  useEffect(() => {
    if (!project || !url) return
    let live = true
    apiFetch(`/api/v1/projects/${project}/clip`, {
      method: 'POST',
      body: JSON.stringify({ url }),
    })
      .then(async (res) => {
        const body = await res.json().catch(() => ({}))
        if (!live) return
        if (!res.ok) setError(body.detail ?? 'could not clip that page')
        else setResult(body.already ? 'Already in this project.' : 'Added. The agent can read it with the other web pages.')
      })
      .catch((e) => live && setError(e instanceof Error ? e.message : String(e)))
    return () => {
      live = false
    }
  }, [project, url])

  return (
    <section className="page" aria-label="Clip a page">
      <div className="page-head">
        <h2 className="page-title">Clip a page</h2>
        <p className="page-sub">
          Drag this bookmarklet to your bookmarks bar. On a page, it opens {PRODUCT} and adds that address to the selected
          project.
        </p>
      </div>
      <div className="card">
        <div className="card-body stack">
          <a href={bookmarklet}>Clip to {PRODUCT}</a>
          {!project && <p className="empty">Choose a project first, then use the bookmarklet.</p>}
          {url && <p className="muted small">{url}</p>}
          {result && <p>{result}</p>}
          {error && (
            <p className="error" role="alert">
              {error}
            </p>
          )}
        </div>
      </div>
    </section>
  )
}
