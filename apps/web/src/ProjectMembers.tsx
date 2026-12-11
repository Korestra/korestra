// SPDX-License-Identifier: Apache-2.0
/** The project's people: who has a role in it, and which. */
import { useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { apiFetch, problemOf } from './session'
import { Slot } from './registry'

interface MembersBody {
  can_manage: boolean
  members: Array<{ principal_id: string; email: string | null; display_name: string | null; role: string }>
  org_members?: Array<{ principal_id: string; email: string | null; display_name: string | null }>
}

const PROJECT_ROLES: Array<[string, string]> = [
  ['project_admin', 'Project admin — credentials, model, members'],
  ['reviewer', 'Reviewer — decides conflicts'],
  ['contributor', 'Contributor — adds material'],
  ['reader', 'Reader — asks and reads'],
]

export function ProjectMembers({ project }: { project: string }) {
  const client = useQueryClient()
  const q = useQuery({
    queryKey: ['project-members', project],
    queryFn: async (): Promise<MembersBody> => {
      const res = await apiFetch(`/api/v1/projects/${project}/members`)
      if (!res.ok) throw new Error(await problemOf(res))
      return res.json()
    },
    retry: false,
  })
  const [who, setWho] = useState('')
  const [role, setRole] = useState('reader')
  const [error, setError] = useState<string | null>(null)
  if (q.isPending || q.isError) return null
  const m = q.data
  async function grant(principal: string, r: string) {
    setError(null)
    const res = await apiFetch(`/api/v1/projects/${project}/members/${principal}`, {
      method: 'PUT',
      body: JSON.stringify({ role: r }),
    })
    if (!res.ok) setError(await problemOf(res))
    await client.invalidateQueries({ queryKey: ['project-members', project] })
  }
  const changed = async (problem: string | null) => {
    setError(problem)
    await client.invalidateQueries({ queryKey: ['project-members', project] })
  }
  const outside = (m.org_members ?? []).filter((o) => !m.members.some((x) => x.principal_id === o.principal_id))
  // A project keeps one project admin: the screen does not offer to demote or
  // remove the last.
  const admins = m.members.filter((x) => x.role === 'project_admin').length
  const lastAdmin = (role: string) => role === 'project_admin' && admins < 2
  return (
    <section className="card" style={{ marginTop: '1rem' }} data-testid="project-members">
      <div className="card-body">
        <h3 className="card-title">Members</h3>
        <p className="muted small">
          Only people with a role here read this project. Project admins set its credentials and model.
        </p>
        {error && <p className="alert">{error}</p>}
        <div className="usage-table-wrap">
          <table className="usage-table">
          <thead>
            <tr>
              <th>Person</th>
              <th>Role</th>
              {m.can_manage && <th />}
            </tr>
          </thead>
          <tbody>
            {m.members.map((x) => (
              <tr key={x.principal_id}>
                <td>{x.display_name ? `${x.display_name} · ${x.email ?? ''}` : (x.email ?? x.principal_id)}</td>
                <td>
                  {m.can_manage ? (
                    <select
                      className="input"
                      value={x.role}
                      aria-label={`Role of ${x.email ?? x.principal_id}`}
                      disabled={lastAdmin(x.role)}
                      title={lastAdmin(x.role) ? 'The only project admin: make someone else project admin first' : undefined}
                      onChange={(e) => grant(x.principal_id, e.target.value)}
                    >
                      {PROJECT_ROLES.map(([v]) => (
                        <option key={v} value={v}>
                          {v.replace('_', ' ')}
                        </option>
                      ))}
                    </select>
                  ) : (
                    x.role.replace('_', ' ')
                  )}
                </td>
                {m.can_manage && (
                  <td>
                    {lastAdmin(x.role) ? (
                      <span className="faint small">the only project admin</span>
                    ) : (
                      // An action on the person another package adds; it
                      // reports a problem (or null) through `changed`.
                      <Slot name="project-members.person" project={project} principal={x.principal_id} changed={changed} />
                    )}
                  </td>
                )}
              </tr>
            ))}
          </tbody>
          </table>
        </div>
        {m.can_manage && outside.length > 0 && (
          <div className="row" style={{ marginTop: '0.75rem' }}>
            <select className="input" aria-label="Person to add" value={who} onChange={(e) => setWho(e.target.value)}>
              <option value="">Add someone from the organization…</option>
              {outside.map((o) => (
                <option key={o.principal_id} value={o.principal_id}>
                  {o.display_name ? `${o.display_name} · ${o.email ?? ''}` : (o.email ?? o.principal_id)}
                </option>
              ))}
            </select>
            <select className="input" aria-label="Role" value={role} onChange={(e) => setRole(e.target.value)}>
              {PROJECT_ROLES.map(([v, label]) => (
                <option key={v} value={v}>
                  {label}
                </option>
              ))}
            </select>
            <button
              type="button"
              className="btn btn-primary"
              disabled={!who}
              onClick={async () => {
                await grant(who, role)
                setWho('')
              }}
            >
              Add
            </button>
          </div>
        )}
        {m.can_manage && outside.length === 0 && (
          <p className="hint">Everyone in the organization has a role here. Invite more people on Organization.</p>
        )}
      </div>
    </section>
  )
}

