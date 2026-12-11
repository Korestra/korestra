// SPDX-License-Identifier: Apache-2.0
import { useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { apiFetch, problemOf } from './session'
import type { Me } from './Account'
import { confirmDialog } from './ui'
import { ModelFields, type Edits, type ProjectSetting } from './SettingFields'
import { Slot, text } from './registry'

// An organization's people: its
// owners and admins invite people, set their organization role and remove
// them. Invitations are links to pass on — this build sends no email.

export interface Member {
  principal_id: string
  account_id: string | null
  email: string | null
  display_name: string | null
  role: 'owner' | 'admin' | 'member'
  status: string
  /** `password`, or a way to sign in another package adds. */
  sign_in: string
  projects: Array<{ project_id: string; name: string | null; role: string }>
}

export interface Invite {
  id: string
  email: string | null
  role: string
  project: { project_id: string; name: string | null; role: string } | null
  created_at: string
  expires_at: string
}

interface OrgBody {
  org: { id: string; name: string; slug: string; [more: string]: unknown }
  role: string
  members?: Member[]
  invites?: Invite[]
}

export function CopyLink({ url, label = 'Invitation link' }: { url: string; label?: string }) {
  const [copied, setCopied] = useState(false)
  return (
    <div className="notice" data-testid="copy-link" style={{ marginTop: '0.75rem' }}>
      <div className="label">{label} — pass it on yourself; it works once.</div>
      <div className="row">
        <input className="input" readOnly value={url} aria-label={label} onFocus={(e) => e.target.select()} />
        <button
          type="button"
          className="btn btn-sm"
          onClick={async () => {
            try {
              await navigator.clipboard.writeText(url)
              setCopied(true)
            } catch {
              setCopied(false)
            }
          }}
        >
          {copied ? 'Copied' : 'Copy'}
        </button>
      </div>
    </div>
  )
}

/** Invite someone: email (optional — binds the link to it), role, project. */
export function InviteForm({
  endpoint,
  mayInviteOwner,
  projects,
  onSent,
}: {
  endpoint: string
  mayInviteOwner: boolean
  projects: Array<{ id: string; name: string }>
  onSent?: () => void
}) {
  const [email, setEmail] = useState('')
  const [role, setRole] = useState('member')
  const [project, setProject] = useState('')
  const [projectRole, setProjectRole] = useState('reader')
  const [link, setLink] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)
  return (
    <form
      data-testid="invite-form"
      onSubmit={async (e) => {
        e.preventDefault()
        setError(null)
        setLink(null)
        const res = await apiFetch(endpoint, {
          method: 'POST',
          body: JSON.stringify({
            email: email.trim() || undefined,
            role,
            project_id: project || undefined,
            project_role: project ? projectRole : undefined,
          }),
        })
        if (!res.ok) {
          setError(await problemOf(res))
          return
        }
        setLink((await res.json()).invite_url)
        setEmail('')
        onSent?.()
      }}
    >
      <div className="row invite-fields">
        <label className="field">
          <span className="label">Email (optional)</span>
          <input
            className="input"
            type="email"
            placeholder="Only this address may use the link"
            value={email}
            onChange={(e) => setEmail(e.target.value)}
          />
        </label>
        <label className="field">
          <span className="label">Organization role</span>
          <select className="input" value={role} onChange={(e) => setRole(e.target.value)}>
            <option value="member">Member</option>
            <option value="admin">Admin — invites people, makes projects</option>
            {mayInviteOwner && <option value="owner">Owner</option>}
          </select>
        </label>
        {projects.length > 0 && (
          <>
            <label className="field">
              <span className="label">Project</span>
              <select className="input" value={project} onChange={(e) => setProject(e.target.value)}>
                <option value="">Don’t add to a project</option>
                {projects.map((p) => (
                  <option key={p.id} value={p.id}>
                    {p.name}
                  </option>
                ))}
              </select>
            </label>
            {project && (
              <label className="field">
                <span className="label">Project role</span>
                <select className="input" value={projectRole} onChange={(e) => setProjectRole(e.target.value)}>
                  <option value="reader">Reader</option>
                  <option value="contributor">Contributor</option>
                  <option value="reviewer">Reviewer</option>
                  <option value="project_admin">Project admin</option>
                </select>
              </label>
            )}
          </>
        )}
      </div>
      <div className="row">
        <button type="submit" className="btn btn-primary">
          Create invitation
        </button>
      </div>
      {error && <p className="alert">{error}</p>}
      {link && <CopyLink url={link} />}
    </form>
  )
}

export function MembersTable({
  members,
  myRole,
  base,
  onChanged,
}: {
  members: Member[]
  myRole: string
  base: string
  onChanged: () => void
}) {
  const [error, setError] = useState<string | null>(null)
  const owner = myRole === 'owner'
  // The organization keeps one owner: the screen does not offer to demote or
  // remove the last.
  const owners = members.filter((m) => m.status === 'active' && m.role === 'owner').length
  return (
    <>
      {error && <p className="alert">{error}</p>}
      <div className="usage-table-wrap">
        <table className="usage-table" data-testid="members">
        <thead>
          <tr>
            <th>Person</th>
            <th>Role</th>
            <th>Sign-in</th>
            <th>Projects</th>
            <th />
          </tr>
        </thead>
        <tbody>
          {members
            .filter((m) => m.status === 'active')
            .map((m) => (
              <tr key={m.principal_id}>
                <td>{m.display_name ? `${m.display_name} · ${m.email ?? ''}` : (m.email ?? m.principal_id)}</td>
                <td>
                  <select
                    className="input"
                    aria-label={`Role of ${m.email ?? m.principal_id}`}
                    value={m.role}
                    disabled={m.role === 'owner' && (!owner || owners < 2)}
                    title={m.role === 'owner' && owners < 2 ? 'The only owner: make someone else owner first' : undefined}
                    onChange={async (e) => {
                      setError(null)
                      const res = await apiFetch(`${base}/${m.principal_id}`, {
                        method: 'PATCH',
                        body: JSON.stringify({ role: e.target.value }),
                      })
                      if (!res.ok) setError(await problemOf(res))
                      onChanged()
                    }}
                  >
                    <option value="member">member</option>
                    <option value="admin">admin</option>
                    {(owner || m.role === 'owner') && <option value="owner">owner</option>}
                  </select>
                </td>
                <td className="small">{m.sign_in === 'password' ? 'password' : text(`sign-in.${m.sign_in}`, m.sign_in)}</td>
                <td className="small">
                  {m.projects.length === 0
                    ? '—'
                    : m.projects.map((p) => `${p.name ?? p.project_id} (${p.role.replace('_', ' ')})`).join(', ')}
                </td>
                <td>
                  {m.role === 'owner' && owners < 2 ? (
                    <span className="faint small">the only owner</span>
                  ) : (
                  <button
                    type="button"
                    className="btn btn-ghost btn-sm"
                    onClick={async () => {
                      const yes = await confirmDialog({
                        title: `Remove ${m.email ?? 'this person'} from the organization?`,
                        body: 'They lose access to every project of the organization.',
                        confirm: 'Remove',
                        danger: true,
                      })
                      if (!yes) return
                      setError(null)
                      const res = await apiFetch(`${base}/${m.principal_id}`, { method: 'DELETE' })
                      if (!res.ok) setError(await problemOf(res))
                      onChanged()
                    }}
                  >
                    Remove
                  </button>
                  )}
                </td>
              </tr>
            ))}
        </tbody>
        </table>
      </div>
    </>
  )
}

export function OpenInvites({ invites, revoke }: { invites: Invite[]; revoke?: (id: string) => Promise<void> }) {
  if (invites.length === 0) return <p className="hint">No open invitations.</p>
  return (
    <div className="usage-table-wrap">
      <table className="usage-table" data-testid="open-invites">
      <thead>
        <tr>
          <th>For</th>
          <th>Role</th>
          <th>Project</th>
          <th>Expires</th>
          {revoke && <th />}
        </tr>
      </thead>
      <tbody>
        {invites.map((i) => (
          <tr key={i.id}>
            <td>{i.email ?? 'anyone with the link'}</td>
            <td>{i.role}</td>
            <td>{i.project ? `${i.project.name ?? ''} (${i.project.role.replace('_', ' ')})` : '—'}</td>
            <td className="small">{new Date(i.expires_at).toLocaleString()}</td>
            {revoke && (
              <td>
                <button type="button" className="btn btn-ghost btn-sm" onClick={() => revoke(i.id)}>
                  Withdraw
                </button>
              </td>
            )}
          </tr>
        ))}
      </tbody>
        </table>
      </div>
  )
}

/** Sidebar → Organization. */
interface OrgModelBody {
  editable: boolean
  has_model: boolean
  inherited: boolean
  settings?: ProjectSetting[]
}

/**
 * The organization's model:
 * projects with no key of their own use it.
 */
export function OrgModel({ org }: { org: string | undefined }) {
  const client = useQueryClient()
  const q = useQuery({
    queryKey: ['org-model', org],
    queryFn: async (): Promise<OrgModelBody> => {
      const res = await apiFetch('/api/v1/org/model')
      if (!res.ok) throw new Error(await problemOf(res))
      return res.json()
    },
    retry: false,
  })
  const [edits, setEdits] = useState<Edits>({})
  const [round, setRound] = useState(0)
  const [message, setMessage] = useState<string | null>(null)
  if (q.isPending) return <p className="muted small">Loading…</p>
  if (q.isError) return <p className="alert">{(q.error as Error).message}</p>
  const body = q.data
  const changed = Object.keys(edits).length
  const status = body.has_model
    ? body.inherited
      ? 'Projects with no key of their own use it.'
      : text('org-model.not-inherited', 'Set, but not used: each project sets its own.')
    : 'No organization model: each project sets its own.'
  if (!body.editable) return <p className="muted small">{status}</p>
  return (
    <form
      className="stack"
      data-testid="org-model"
      onSubmit={async (e) => {
        e.preventDefault()
        setMessage(null)
        const res = await apiFetch('/api/v1/org/model', { method: 'PUT', body: JSON.stringify({ settings: edits }) })
        if (!res.ok) {
          setMessage(await problemOf(res))
          return
        }
        setEdits({})
        setRound(round + 1)
        setMessage('Saved.')
        await client.invalidateQueries({ queryKey: ['org-model'] })
        await client.invalidateQueries({ queryKey: ['model-list', '/api/v1/org/model/test'] })
      }}
    >
      <p className="muted small">
        {status} {text('org.model-note', 'A project’s own key wins.')}
      </p>
      <ModelFields
        key={round}
        settings={(body.settings ?? []) as ProjectSetting[]}
        edits={edits}
        setEdits={setEdits}
        editable
        local={false}
        scope="organization"
        dirty={changed > 0}
        canList={body.has_model}
      />
      <div className="row">
        <button type="submit" className="btn btn-primary" disabled={changed === 0}>
          Save {changed > 0 ? `(${changed})` : ''}
        </button>
        {message && (
          <span className="hint" role="status">
            {message}
          </span>
        )}
      </div>
    </form>
  )
}


export default function OrgAdmin({ me }: { me: Me }) {
  const client = useQueryClient()
  const q = useQuery({
    queryKey: ['org', me.current_org?.id],
    queryFn: async (): Promise<OrgBody> => {
      const res = await apiFetch('/api/v1/org')
      if (!res.ok) throw new Error(await problemOf(res))
      return res.json()
    },
    retry: false,
  })
  const projects = useQuery({
    queryKey: ['projects-for-invites', me.current_org?.id],
    queryFn: async (): Promise<Array<{ id: string; name: string }>> => {
      const res = await apiFetch('/api/v1/projects')
      return res.ok ? res.json() : []
    },
  })
  const [name, setName] = useState('')
  const refresh = () => void client.invalidateQueries({ queryKey: ['org'] })
  if (q.isPending) return <p className="muted small">Loading…</p>
  if (q.isError)
    return (
      <p className="alert" role="alert">
        {String(q.error.message)}
      </p>
    )
  const org = q.data
  const admin = org.role === 'owner' || org.role === 'admin'
  return (
    <>
      <div className="page-head">
        <h2 className="page-title">{org.org.name}</h2>
        <p className="page-sub">
          Short name <code>{org.org.slug}</code> · you are {org.role}
          <Slot name="org.head" org={org.org} />
        </p>
      </div>
      {!admin && <p className="notice">Only this organization&apos;s owners and admins manage its people.</p>}
      {admin && (
        <>
          <section className="card">
            <div className="card-body">
              <h3 className="card-title">Invite people</h3>
              <InviteForm
                endpoint="/api/v1/org/invites"
                mayInviteOwner={org.role === 'owner'}
                projects={projects.data ?? []}
                onSent={refresh}
              />
            </div>
          </section>
          <section className="card" style={{ marginTop: '1.25rem' }}>
            <div className="card-body">
              <h3 className="card-title">People</h3>
              <MembersTable members={org.members ?? []} myRole={org.role} base="/api/v1/org/members" onChanged={refresh} />
            </div>
          </section>
          <section className="card" style={{ marginTop: '1.25rem' }}>
            <div className="card-body">
              <h3 className="card-title">Open invitations</h3>
              <OpenInvites
                invites={org.invites ?? []}
                revoke={async (id) => {
                  await apiFetch(`/api/v1/org/invites/${id}`, { method: 'DELETE' })
                  refresh()
                }}
              />
            </div>
          </section>
          <section className="card" style={{ marginTop: '1.25rem' }}>
            <div className="card-body">
              <h3 className="card-title">Model</h3>
              <OrgModel org={me.current_org?.id} />
            </div>
          </section>
          <Slot name="org.sections" org={me.current_org?.id} />
          <section className="card" style={{ marginTop: '1.25rem' }}>
            <div className="card-body">
              <h3 className="card-title">Name</h3>
              <form
                className="row"
                onSubmit={async (e) => {
                  e.preventDefault()
                  if (!name.trim()) return
                  await apiFetch('/api/v1/org', { method: 'PATCH', body: JSON.stringify({ name }) })
                  setName('')
                  refresh()
                  void client.invalidateQueries({ queryKey: ['me'] })
                }}
              >
                <input
                  className="input"
                  placeholder={org.org.name}
                  aria-label="Organization name"
                  value={name}
                  onChange={(e) => setName(e.target.value)}
                />
                <button type="submit" className="btn">
                  Rename
                </button>
              </form>
            </div>
          </section>
        </>
      )}
    </>
  )
}
