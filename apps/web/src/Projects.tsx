// SPDX-License-Identifier: Apache-2.0
import { useState } from 'react'
import { useQuery, useMutation, useQueryClient } from '@tanstack/react-query'
import { apiFetch } from './session'
import type { Project, ProjectLink, LifecycleResponse, DeleteResponse } from './types'
import { FULL_ACCESS, selectProject, useAccess, useProjects, useSelectedProject } from './ProjectPicker'
import { useDiscovery } from './Discovery'
import { setView } from './nav'
import { PRODUCT } from './product'

/** What a pasted link looks like it is. The server decides; this only helps
 *  the person see what they typed will be read as. */
function guessOne(v: string): string | null {
  let m = v.match(/^https?:\/\/(?:www\.)?github\.com\/orgs\/([\w.-]+)/i)
  if (m) return `GitHub account ${m[1]}`
  m = v.match(/^https?:\/\/(?:www\.)?github\.com\/([\w.-]+)\/([\w.-]+)/i)
  if (m) return `GitHub repository ${m[1]}/${m[2].replace(/\.git$/, '')}`
  m = v.match(/^https?:\/\/(?:www\.)?github\.com\/([\w.-]+)\/?(?:[?#].*)?$/i)
  if (m) return `GitHub account ${m[1]}`
  m = v.match(/\/wiki\/spaces\/([^/?#]+)\/folder\/(\d+)/i)
  if (m) return `Atlassian · Confluence folder ${m[2]} in space ${m[1].toUpperCase()}`
  m = v.match(/\/wiki\/spaces\/([^/?#]+)(?:\/pages\/(\d+))?/i)
  if (m) return m[2] ? `Atlassian · Confluence page in space ${m[1].toUpperCase()}` : `Atlassian · Confluence space ${m[1].toUpperCase()}`
  m = v.match(/\/browse\/([A-Z][A-Z0-9_]+-\d+)/i)
  if (m) return `Atlassian · Jira issue ${m[1].toUpperCase()}`
  // A search, a saved filter or a board: exactly what it shows (as the server reads it).
  if (/atlassian\.net\/|\/jira\//.test(v)) {
    const query = (() => {
      try {
        return new URL(v).searchParams
      } catch {
        return null
      }
    })()
    const jql = query?.get('jql')?.trim()
    if (jql) return `Atlassian · Jira search ${jql}`
    const filter = query?.get('filter')?.trim()
    if (filter && /^\d+$/.test(filter)) return `Atlassian · Jira filter ${filter}`
    m = v.match(/\/projects\/([A-Z][A-Z0-9_]+)\/boards\/(\d+)/)
    if (m) return `Atlassian · Jira board ${m[2]} in project ${m[1]}`
  }
  m = v.match(/\/jira\/.*\/projects\/([A-Z][A-Z0-9_]+)/)
  if (m) return `Atlassian · Jira project ${m[1]}`
  m = v.match(/drive\.google\.com\/drive\/(?:u\/\d+\/)?folders\/([\w-]{10,})/)
  if (m) return `Google Drive folder ${m[1]}`
  m = v.match(/(?:drive|docs)\.google\.com\/(?:file|document|spreadsheets|presentation|forms|drawings)\/d\/([\w-]{10,})/)
  if (m) return `Google Drive file ${m[1]}`
  m = v.match(/(?:chat\.google\.com\/(?:u\/\d+\/)?(?:room|dm)|#chat\/space)\/([\w-]{10,})(?:\/([\w-]{10,}))?/)
  if (m) return m[2] ? `Google Chat thread in space ${m[1]}` : `Google Chat space ${m[1]}`
  m = v.match(/slack\.com\/archives\/([CGD][A-Z0-9]{8,11})\/p\d+/)
  if (m) return `Slack message in ${m[1]}`
  m = v.match(/slack\.com\/(?:archives|client\/[^/]+)\/([CGD][A-Z0-9]{8,11})/)
  if (m) return `Slack channel ${m[1]}`
  if (/^[\w.-]+\/[\w.-]+$/.test(v)) return `GitHub repository ${v}`
  if (/^[CGD][A-Z0-9]{8,11}$/.test(v)) return `Slack channel ${v}`
  if (/^[A-Z][A-Z0-9_]{1,19}$/.test(v)) return `Atlassian · Jira project ${v}`
  return null
}

/** What a pasted link (or several, separated by spaces, commas or new lines) is. */
export function guessLink(raw: string): string | null {
  const parts = raw.split(/[\s,;]+/).filter(Boolean)
  if (parts.length === 0) return null
  if (parts.length === 1) return guessOne(parts[0])
  const labels = parts.map(guessOne)
  if (labels.some((l) => l === null)) return null
  return `${parts.length} links: ${labels.join('; ')}`
}

const LINK_HELP =
  `Where ${PRODUCT} starts — as many as you like, as narrow as the project: GitHub repositories, a folder of one (…/tree/main/teams/ours) or accounts, Confluence spaces, folders or pages, Jira projects, issues, filters, searches or boards, Slack channels or messages, Google Drive folders or files, Google Chat spaces (paste several at once). A link turns its connector on; logins are on Connectors.`

/** A server refusal in one line; the accepted formats it lists go under it. */
function Refusal({ message, testId }: { message: string; testId: string }) {
  const [first, ...rest] = message.replace(/^invalid_link:\s*/, '').split('\n')
  const more = rest.map((l) => l.trim()).filter(Boolean)
  return (
    <div role="alert" className="alert" data-testid={testId}>
      {first}
      {more.length > 0 && (
        <details className="small">
          <summary>Links {PRODUCT} understands</summary>
          <ul>
            {more.map((l) => (
              <li key={l}>{l.replace(/^[-•]\s*/, '')}</li>
            ))}
          </ul>
        </details>
      )}
    </div>
  )
}

/**
 * What state to SHOW for a project.
 *
 * The server reports the ledger's lifecycle; `archived` is only the V1
 * registry preference, and a deleted project may carry it either way. Falling
 * back to the flag keeps a ledger-less server honest — that mode cannot
 * produce `deleted` at all.
 */
export function lifecycleOf(project: Project): 'active' | 'archived' | 'deleted' {
  return project.lifecycle ?? (project.archived ? 'archived' : 'active')
}

export const plural = (n: number, one: string) => `${n} ${one}${n === 1 ? '' : 's'}`

/** What makes a project: its name, what it is about and where its knowledge
 *  lives. Sent to `endpoint` with `method`; `onMade` gets what the server
 *  made. Without sign-in, or by an administrator, it sets the project up. */
export function ProjectForm({
  endpoint,
  method,
  title,
  sub,
  submit,
  submitting,
  onCancel,
  onMade,
}: {
  endpoint: string
  method: 'POST' | 'PUT'
  title: string
  sub: string
  submit: string
  submitting: string
  onCancel?: () => void
  /** May return a promise: the form stays busy until it is done (the new
   *  project is listed and opened), instead of showing an empty form. */
  onMade: (project: Project) => void | Promise<void>
}) {
  const [name, setName] = useState('')
  const [description, setDescription] = useState('')
  const [links, setLinks] = useState<string[]>([''])
  const [createError, setCreateError] = useState<string | null>(null)
  const createMutation = useMutation({
    mutationFn: async () => {
      setCreateError(null)
      const res = await apiFetch(endpoint, {
        method,
        body: JSON.stringify({
          name,
          description,
          links: links.map((l) => l.trim()).filter(Boolean),
        }),
      })
      const data = await res.json()
      if (!res.ok) {
        throw new Error(data.detail ?? data.error ?? `Error ${res.status}`)
      }
      return data as Project
    },
    onSuccess: async (made) => {
      await onMade(made)
      setName('')
      setDescription('')
      setLinks([''])
    },
    onError: (err: Error) => {
      setCreateError(err.message)
    },
  })
  return (
    <section className="card" style={{ maxWidth: 760 }}>
      <div className="card-header">
        <div>
          <h2 className="card-title">{title}</h2>
          <p className="card-sub">{sub}</p>
        </div>
        {onCancel && (
          <button className="btn btn-ghost btn-sm" onClick={onCancel}>
            Cancel
          </button>
        )}
      </div>
      <div className="card-body">
        {createError && <Refusal message={createError} testId="create-error" />}
        <form
          onSubmit={(e) => {
            e.preventDefault()
            createMutation.mutate()
          }}
        >
        <div className="field">
          <label className="label" htmlFor="korestra-name">
            Name
          </label>
          <input
            id="korestra-name"
            className="input"
            type="text"
            required
            value={name}
            onChange={(e) => setName(e.target.value)}
            placeholder="Payments Core"
            data-testid="project-name-input"
          />
        </div>
        <div className="field">
          <label className="label" htmlFor="korestra-description">
            Description
          </label>
          <textarea
            id="korestra-description"
            className="input"
            rows={3}
            value={description}
            onChange={(e) => setDescription(e.target.value)}
            placeholder="What the project is, who it is for, what matters about it"
            data-testid="project-description-input"
          />
        </div>
        <fieldset className="field link-fields">
          <legend className="label">Where to start (links, optional)</legend>
          <p className="hint small">{LINK_HELP}</p>
          {links.map((value, i) => (
            <div className="row link-row" key={i}>
              <input
                className="input"
                type="text"
                value={value}
                onChange={(e) => setLinks(links.map((l, j) => (j === i ? e.target.value : l)))}
                placeholder="https://github.com/acme/api"
                aria-label={`Source link ${i + 1}`}
                data-testid={`project-link-input-${i}`}
              />
              {links.length > 1 && (
                <button
                  type="button"
                  className="btn btn-ghost btn-sm"
                  onClick={() => setLinks(links.filter((_, j) => j !== i))}
                  aria-label={`Remove source link ${i + 1}`}
                >
                  ×
                </button>
              )}
              {value.trim() && (
                <span className="faint small link-guess" data-testid={`project-link-guess-${i}`}>
                  {guessLink(value) ?? 'not recognized'}
                </span>
              )}
            </div>
          ))}
          <button
            type="button"
            className="btn btn-sm btn-ghost"
            onClick={() => setLinks([...links, ''])}
            data-testid="add-link-field-button"
          >
            + Add another link
          </button>
        </fieldset>
          <button
            className="btn btn-primary"
            type="submit"
            disabled={createMutation.isPending}
            data-testid="create-project-button"
          >
            {createMutation.isPending ? submitting : submit}
          </button>
        </form>
      </div>
    </section>
  )
}

/** The project: set it up when there is none yet, else what it is. */
export function ProjectsView({ canCreate = true }: { canCreate?: boolean }) {
  const queryClient = useQueryClient()
  const projects = useProjects()
  const row = projects.data?.[0]
  return (
    <>
      <div className="page-head">
        <div>
          <h2 className="page-title">{row ? row.name : 'Set up the project'}</h2>
          <p className="page-sub">
            {row
              ? 'What it is about and where its knowledge lives; change them on Settings and Sources.'
              : 'What it is about, and where its knowledge lives. The agent finds the rest.'}
          </p>
        </div>
      </div>
      {projects.isLoading && <p className="muted small">Loading the project…</p>}
      {!projects.isLoading && !row && !canCreate && (
        <div className="empty" data-testid="no-projects">
          The project is not set up yet. An administrator sets it up.
        </div>
      )}
      {!projects.isLoading && !row && canCreate && (
        <ProjectForm
          endpoint="/api/v1/project"
          method="PUT"
          title="The project"
          sub="What it is about, and where its knowledge lives"
          submit="Set up the project"
          submitting="Setting up…"
          onMade={async () => {
            await queryClient.invalidateQueries({ queryKey: ['projects'] })
            // A new project starts on its sources: links are read, files can be added.
            setView('sources')
          }}
        />
      )}
      {row && <ProjectPart part="about" />}
    </>
  )
}

type ProjectPartId = 'about' | 'links' | 'lifecycle'

/** One part of the selected project's setup, on the page that owns it:
 * About on Settings → General, the links on
 *  Sources, Archive or delete on Settings. */
export function ProjectPart({ part }: { part: ProjectPartId }) {
  const projectId = useSelectedProject()
  if (!projectId) return <p className="empty">Set the project up first.</p>
  return <ProjectDetails key={projectId} projectId={projectId} part={part} onDeleted={() => selectProject(null)} />
}

function ProjectDetails({
  projectId,
  part,
  onDeleted,
}: {
  projectId: string
  part: ProjectPartId
  onDeleted: () => void
}) {
  const queryClient = useQueryClient()
  const [editError, setEditError] = useState<string | null>(null)
  const [saved, setSaved] = useState(false)
  const [linkError, setLinkError] = useState<string | null>(null)
  const [newLink, setNewLink] = useState('')

  // Lifecycle state. The server owns the truth: these hold only what the
  // server reported back, never a locally-assumed outcome.
  const [lifecycleNote, setLifecycleNote] = useState<string | null>(null)
  const [lifecycleError, setLifecycleError] = useState<string | null>(null)
  const [showDeleteConfirm, setShowDeleteConfirm] = useState(false)
  const [deleteConfirmText, setDeleteConfirmText] = useState('')

  // Edit fields
  const [editName, setEditName] = useState('')
  const [editDescription, setEditDescription] = useState('')

  // What this person may do here, as the server says:
  // an organization admin without a role in
  // the project sees only what they administer.
  const access = useAccess() ?? FULL_ACCESS
  const noRole = !access.read

  const projectQuery = useQuery({
    queryKey: ['project', projectId],
    queryFn: async (): Promise<Project> => {
      const res = await apiFetch(`/api/v1/projects/${projectId}`)
      if (!res.ok) throw new Error('Project not found')
      const data: Project = await res.json()
      setEditName(data.name)
      setEditDescription(data.description ?? '')
      return data
    },
  })

  const updateMutation = useMutation({
    mutationFn: async () => {
      setEditError(null)
      setSaved(false)
      if (!projectQuery.data) return
      const res = await apiFetch(`/api/v1/projects/${projectId}`, {
        method: 'PATCH',
        body: JSON.stringify({
          expected_version: projectQuery.data.settings_version,
          name: editName,
          slug: projectQuery.data.slug,
          description: editDescription,
          archived: projectQuery.data.archived,
        }),
      })
      const data = await res.json()
      if (!res.ok) {
        throw new Error(data.error || `Error ${res.status}`)
      }
      return data as Project
    },
    onSuccess: () => {
      setSaved(true)
      queryClient.invalidateQueries({ queryKey: ['projects'] })
      queryClient.invalidateQueries({ queryKey: ['project', projectId] })
    },
    onError: (err: Error) => {
      setEditError(err.message)
    },
  })

  // Archive/unarchive go through the DEDICATED lifecycle routes, not the
  // settings PATCH: only those stop collection, and only they can report
  // what was actually stopped.
  const lifecycleMutation = useMutation({
    mutationFn: async (action: 'archive' | 'unarchive') => {
      setLifecycleError(null)
      setLifecycleNote(null)
      const res = await apiFetch(`/api/v1/projects/${projectId}/${action}`, {
        method: 'POST',
        body: JSON.stringify({ reason: `operator ${action} from the projects view` }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || data.detail || `Error ${res.status}`)
      return data as LifecycleResponse
    },
    onSuccess: (data) => {
      // Report the SERVER-confirmed state and consequence verbatim.
      const consequence =
        data.note ??
        (data.collection_stopped
          ? 'The agent no longer runs for it.'
          : data.collection_resumed
            ? 'The agent runs for it again.'
            : '')
      setLifecycleNote(`${data.lifecycle === 'archived' ? 'Archived' : 'Active again'}. ${consequence}`)
      queryClient.invalidateQueries({ queryKey: ['projects'] })
      queryClient.invalidateQueries({ queryKey: ['project', projectId] })
      // Collection health reflects schedules, which just changed.
      queryClient.invalidateQueries({ queryKey: ['collection-health'] })
    },
    onError: (err: Error) => setLifecycleError(err.message),
  })

  const deleteMutation = useMutation({
    mutationFn: async (confirmSlug: string) => {
      setLifecycleError(null)
      const res = await apiFetch(`/api/v1/projects/${projectId}`, {
        method: 'DELETE',
        body: JSON.stringify({
          confirm_slug: confirmSlug,
          reason: 'operator deletion from the projects view',
        }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || data.detail || `Error ${res.status}`)
      return data as DeleteResponse
    },
    onSuccess: () => {
      // Every derived surface must be dropped from the client cache too, so
      // no stale answer/review/search result for a deleted project survives
      // in the UI. The server already refuses it; this keeps them agreeing.
      queryClient.removeQueries({ queryKey: ['project', projectId] })
      queryClient.invalidateQueries({ queryKey: ['projects'] })
      queryClient.invalidateQueries({ queryKey: ['collection-health'] })
      setShowDeleteConfirm(false)
      setDeleteConfirmText('')
      // Deselect: every page reads the shared selection and must not keep
      // pointing at a deleted project.
      onDeleted()
    },
    onError: (err: Error) => setLifecycleError(err.message),
  })

  // What Korestra found is the project's content: not read without a role in it.
  const discovery = useDiscovery(projectId, !noRole && part === 'links')
  const linkCounts = (id: string) => {
    const l = discovery.data?.links.find((x) => x.id === id)
    if (!l || l.kind === 'github_owner') return null
    if (l.about_project + l.set_aside === 0) return null
    return (
      <span className="faint small" data-testid={`link-counts-${id}`}>
        {plural(l.about_project, 'item')} about this project
        {l.set_aside > 0 ? `, ${l.set_aside} set aside (about something else)` : ''}
      </span>
    )
  }

  const addLinkMutation = useMutation({
    mutationFn: async (url: string) => {
      setLinkError(null)
      const res = await apiFetch(`/api/v1/projects/${projectId}/links`, {
        method: 'POST',
        body: JSON.stringify({ url }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.detail || data.error || `Error ${res.status}`)
      return data as ProjectLink
    },
    onSuccess: () => {
      setNewLink('')
      queryClient.invalidateQueries({ queryKey: ['discovery', projectId] })
      queryClient.invalidateQueries({ queryKey: ['project', projectId] })
      queryClient.invalidateQueries({ queryKey: ['projects'] })
      queryClient.invalidateQueries({ queryKey: ['collection-health'] })
    },
    onError: (err: Error) => setLinkError(err.message),
  })

  const removeLinkMutation = useMutation({
    mutationFn: async (linkId: string) => {
      setLinkError(null)
      const res = await apiFetch(`/api/v1/projects/${projectId}/links/${linkId}`, {
        method: 'DELETE',
      })
      if (!res.ok) {
        const data = await res.json().catch(() => ({}))
        throw new Error(data.error || `Error ${res.status}`)
      }
    },
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ['project', projectId] })
      queryClient.invalidateQueries({ queryKey: ['projects'] })
    },
    onError: (err: Error) => setLinkError(err.message),
  })

  if (projectQuery.isLoading) return <p className="muted">Loading project…</p>
  if (projectQuery.isError || !projectQuery.data) {
    return (
      <div role="alert" className="card">
        <div className="card-body">
          <p>Project not found.</p>
        </div>
      </div>
    )
  }

  const proj = projectQuery.data
  const lifecycle = lifecycleOf(proj)
  // Deletion is terminal. Once the tombstone exists, every control that would
  // change or revive this project can only fail, so the screen must not offer
  // one: a disabled-looking "Unarchive" still reads as "recoverable".
  const deleted = lifecycle === 'deleted'
  const dirty = editName !== proj.name || editDescription !== (proj.description ?? '')

  return (
    <div className="stack" data-testid="project-details">
      {noRole && part === 'about' && (
        <p className="notice" role="status" data-testid="no-project-role">
          You have no role in this project, so its content — memory, agent runs, coverage, uploads — is not shown.
          Organization owners and admins can give a role (themselves included) on Settings → Members.
        </p>
      )}
      {part === 'about' && (
          <section className="card">
            <div className="card-header">
              <h3 className="card-title">About</h3>
            </div>
            <div className="card-body">
              {editError && (
                <div role="alert" className="alert" data-testid="edit-error">
                  {editError}
                </div>
              )}
              {proj.description && deleted && (
                <p className="small" data-testid="project-description">
                  {proj.description}
                </p>
              )}
              <form
                onSubmit={(e) => {
                  e.preventDefault()
                  updateMutation.mutate()
                }}
              >
                <div className="field">
                  <label className="label" htmlFor="korestra-edit-name">
                    Name
                  </label>
                  <input
                    id="korestra-edit-name"
                    className="input"
                    type="text"
                    value={editName}
                    disabled={deleted}
                    onChange={(e) => setEditName(e.target.value)}
                    data-testid="edit-name-input"
                  />
                </div>
                <div className="field">
                  <label className="label" htmlFor="korestra-edit-description">
                    Description
                  </label>
                  <textarea
                    id="korestra-edit-description"
                    className="input"
                    rows={4}
                    value={editDescription}
                    disabled={deleted}
                    onChange={(e) => setEditDescription(e.target.value)}
                    data-testid="edit-description-input"
                  />
                  <span className="hint">The agent decides what belongs to the project from its name and description.</span>
                </div>
                {deleted ? (
                  <p className="hint" data-testid="settings-locked-note">
                    This project was deleted; it cannot be changed.
                  </p>
                ) : (
                  <div className="row">
                    <button
                      className="btn btn-primary"
                      type="submit"
                      disabled={updateMutation.isPending || !dirty}
                      data-testid="save-settings-button"
                    >
                      {updateMutation.isPending ? 'Saving…' : 'Save'}
                    </button>
                    {saved && !dirty && <span className="faint small">Saved.</span>}
                  </div>
                )}
              </form>
            </div>
          </section>
      )}

      {part === 'links' && (
          <section className="card" aria-label="Sources">
            <div className="card-header">
              <div>
                <h3 className="card-title">Sources you gave</h3>
                <p className="card-sub">
                  Where {PRODUCT} starts. A link is exactly what it points at: a folder or page and what is under it, a
                  path, an issue and its children, a message and its thread.
                </p>
              </div>
            </div>
            <div className="card-body">
              {linkError && <Refusal message={linkError} testId="link-error" />}
              {(proj.links ?? []).length === 0 && (
                <div className="empty" data-testid="no-links">
                  No links yet. Add a link below — a folder, a page, a channel, a repository, an issue — to tell {PRODUCT}
                  where to start, or upload files on Uploads. Until then {PRODUCT} looks for this project in your connected
                  tools by its name and description.
                </div>
              )}
              {(proj.links ?? []).length > 0 && (
                <ul className="project-list" data-testid="links-list">
                  {(proj.links ?? []).map((l) => (
                    <li key={l.id} className="project-item link-item">
                      <div className="project-name">
                        <strong>{l.label}</strong>
                      </div>
                      <div className="project-meta link-meta">
                        {/* The address only when the name does not already say it. */}
                        {!l.label.includes(l.url) && <code className="small">{l.url}</code>}
                        {linkCounts(l.id)}
                        {!deleted && (
                          <button
                            type="button"
                            className="btn btn-ghost btn-sm"
                            disabled={removeLinkMutation.isPending}
                            onClick={() => removeLinkMutation.mutate(l.id)}
                            aria-label={`Remove ${l.label}`}
                          >
                            Remove
                          </button>
                        )}
                      </div>
                    </li>
                  ))}
                </ul>
              )}
              {!deleted && (
                <form
                  className="row"
                  style={{ marginTop: '0.75rem' }}
                  onSubmit={(e) => {
                    e.preventDefault()
                    if (newLink.trim()) addLinkMutation.mutate(newLink.trim())
                  }}
                >
                  <input
                    className="input"
                    type="text"
                    value={newLink}
                    onChange={(e) => setNewLink(e.target.value)}
                    placeholder="Paste a link (or several)"
                    aria-label="New source link"
                    data-testid="new-link-input"
                  />
                  <button
                    className="btn"
                    type="submit"
                    disabled={addLinkMutation.isPending || !newLink.trim()}
                    data-testid="add-link-button"
                  >
                    {addLinkMutation.isPending ? 'Adding…' : 'Add'}
                  </button>
                  {newLink.trim() && (
                    <span className="faint small">{guessLink(newLink) ?? 'not recognized'}</span>
                  )}
                </form>
              )}
            </div>
          </section>

      )}

      {part === 'lifecycle' && (
        <section className="card" aria-label="Lifecycle">
          <div className="card-header">
            <div>
              <h3 className="card-title">
                Archive or delete{' '}
                <span
                  className={`badge ${lifecycle === 'deleted' ? 'danger' : lifecycle === 'archived' ? 'warn' : 'ok'}`}
                  data-testid="project-status"
                >
                  {lifecycle === 'deleted' ? 'Deleted' : lifecycle === 'archived' ? 'Archived' : 'Active'}
                </span>
              </h3>
              <p className="card-sub">
                Archiving stops the agent but keeps everything readable, and can be undone. Deleting hides the
                project&apos;s memory and answers at once and cannot be undone.
              </p>
            </div>
          </div>
          <div className="card-body stack">
            {lifecycleNote && (
              <p className="hint" role="status" aria-live="polite" data-testid="lifecycle-status">
                {lifecycleNote}
              </p>
            )}
            {lifecycleError && (
              <p role="alert" className="error" data-testid="lifecycle-error">
                {lifecycleError}
              </p>
            )}
            {deleted && (
              <p className="hint" data-testid="lifecycle-terminal-note">
                This project was deleted. Nothing of it is shown or answered any more, and the deletion cannot be
                undone. What was collected is kept until it is purged.
              </p>
            )}
            {!deleted && (
              <div className="row">
                <button
                  className="btn"
                  type="button"
                  disabled={lifecycleMutation.isPending}
                  onClick={() => lifecycleMutation.mutate(lifecycle === 'archived' ? 'unarchive' : 'archive')}
                  data-testid="archive-toggle-button"
                >
                  {lifecycle === 'archived' ? 'Unarchive project' : 'Archive project'}
                </button>
                {!showDeleteConfirm && access.org_admin && (
                  <button
                    className="btn btn-danger"
                    type="button"
                    onClick={() => setShowDeleteConfirm(true)}
                    data-testid="delete-project-button"
                  >
                    Delete project…
                  </button>
                )}
              </div>
            )}
            {!deleted && showDeleteConfirm && (
              <div className="stack danger-zone" data-testid="delete-confirm-panel">
                <p className="hint">
                  Every answer, citation and search result of this project stops at once. Type{' '}
                  <code>{proj.slug}</code> to confirm.
                </p>
                <input
                  className="input"
                  type="text"
                  value={deleteConfirmText}
                  onChange={(e) => setDeleteConfirmText(e.target.value)}
                  aria-label="Type the project slug to confirm deletion"
                  data-testid="delete-confirm-input"
                />
                <div className="row">
                  <button
                    className="btn btn-danger-solid"
                    type="button"
                    disabled={deleteConfirmText.trim() !== proj.slug || deleteMutation.isPending}
                    onClick={() => deleteMutation.mutate(deleteConfirmText.trim())}
                    data-testid="delete-confirm-button"
                  >
                    {deleteMutation.isPending ? 'Deleting…' : 'Delete for good'}
                  </button>
                  <button
                    className="btn btn-ghost"
                    type="button"
                    onClick={() => {
                      setShowDeleteConfirm(false)
                      setDeleteConfirmText('')
                    }}
                    data-testid="delete-cancel-button"
                  >
                    Cancel
                  </button>
                </div>
              </div>
            )}
          </div>
        </section>
      )}
    </div>
  )
}
