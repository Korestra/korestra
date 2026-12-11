// SPDX-License-Identifier: Apache-2.0
import { useQuery } from '@tanstack/react-query'
import { apiFetch } from './session'
import { currentProjectSource, type ProjectSource } from './registry'

const KEY = 'korestra.review.project'
/** Fired when the selected project changes anywhere in the app. */
export const PROJECT_CHANGE_EVENT = 'korestra-project-change'
/** What the person may do in a project; the
 *  server sends it in shared mode only — absent, the local owner may do
 *  everything. */
export interface ProjectAccess {
  role: string | null
  read: boolean
  review: boolean
  propose: boolean
  manage: boolean
  sources: boolean
  members: boolean
  org_admin: boolean
}

export const FULL_ACCESS: ProjectAccess = {
  role: null,
  read: true,
  review: true,
  propose: true,
  manage: true,
  sources: true,
  members: true,
  org_admin: true,
}

export interface ProjectRow {
  id: string
  name: string
  slug: string
  lifecycle?: string
  access?: ProjectAccess
}

/** The project in the address (`?project=`) wins: a link opens that project. */
function fromAddress(): string | null {
  try {
    return new URLSearchParams(window.location.search).get('project')
  } catch {
    return null
  }
}

/** The project the address (or this tab) names. */
export function projectInAddress(): string | null {
  const linked = fromAddress()
  if (linked && linked !== sessionStorage.getItem(KEY)) sessionStorage.setItem(KEY, linked)
  return linked ?? sessionStorage.getItem(KEY)
}

/** Keep `?project=` in the address in step with the selection, so a page can be linked to. */
export function writeAddress(id: string | null) {
  const params = new URLSearchParams(window.location.search)
  if (id) params.set('project', id)
  else params.delete('project')
  const query = params.toString()
  const url = `${window.location.pathname}${query ? `?${query}` : ''}${window.location.hash}`
  if (url !== `${window.location.pathname}${window.location.search}${window.location.hash}`)
    window.history.replaceState(window.history.state, '', url)
}

/** Select a project everywhere: every page shows the same one. */
export function selectProject(id: string | null) {
  if (id) sessionStorage.setItem(KEY, id)
  else sessionStorage.removeItem(KEY)
  writeAddress(id)
  window.dispatchEvent(new Event(PROJECT_CHANGE_EVENT))
}

/** The project every page shows, outside a component: the registered source's. */
export function selectedProject(): string | null {
  return currentProjectSource().current()
}

/** The project every page shows: the registered source's. */
export function useSelectedProject(): string | null {
  return currentProjectSource().useSelectedProject()
}

/** The projects a person can pick: the registered source's. */
export function useProjects() {
  return currentProjectSource().useProjects()
}

/** The selected project's row, for pages that name it. */
export function useSelectedProjectRow(): ProjectRow | null {
  const id = useSelectedProject()
  const projects = useProjects()
  return projects.data?.find((p) => p.id === id) ?? null
}

/** What the person may do in the selected project: nothing while the list
 *  loads or when no project is selected; everything in local mode. */
export function useAccess(): ProjectAccess | null {
  const row = useSelectedProjectRow()
  if (!row) return null
  return row.access ?? FULL_ACCESS
}

/** The one project's id, once it was read. */
let theProject: string | null = null

/** The installation's one project (`GET /api/v1/project`): a list of one,
 *  or none before it is set up. Shares the `projects` cache key, so setting
 *  it up or deleting it refreshes every page. */
export function useTheProject() {
  return useQuery({
    queryKey: ['projects', 'picker'],
    queryFn: async (): Promise<ProjectRow[]> => {
      const r = await apiFetch('/api/v1/project')
      if (!r.ok) return []
      const row = (await r.json()) as ProjectRow
      const rows = row && row.id && row.lifecycle !== 'deleted' ? [row] : []
      theProject = rows[0]?.id ?? null
      return rows
    },
    retry: false,
  })
}

/** Where the projects come from in an installation with one project. */
export const ONE_PROJECT: ProjectSource = {
  useProjects: useTheProject,
  useSelectedProject: () => useTheProject().data?.[0]?.id ?? null,
  current: () => theProject,
}

/** The project's name at the top of the sidebar, or the way to set it up. */
export function TheProject() {
  const projects = useProjects()
  const row = projects.data?.[0]
  if (!projects.data) return <p className="muted small project-switcher">Loading the project…</p>
  if (!row)
    return (
      <div className="project-switcher" role="status" data-testid="no-projects">
        <span className="muted small">No project yet.</span>
      </div>
    )
  return (
    <div className="project-switcher" data-testid="the-project">
      <span className="avatar square" style={tint(row.name)} aria-hidden="true">
        {row.name.trim().charAt(0).toUpperCase()}
      </span>
      <span className="project-switcher-field">
        <strong>{row.name}</strong>
        {roleWords(row.access?.role) && <span className="project-switcher-sub">{roleWords(row.access?.role)}</span>}
      </span>
    </div>
  )
}

/** The person's role in words, for the line under the project's name. */
export function roleWords(role: string | null | undefined): string | null {
  if (!role) return null
  return { project_admin: 'Project admin', reviewer: 'Reviewer', contributor: 'Contributor', reader: 'Reader' }[role] ?? role
}

/** A quiet tint per project, so the same project always looks the same. */
const TINTS = [
  ['#e9e6fd', '#4b3fc0'],
  ['#dcefe6', '#1f6b47'],
  ['#fde7d6', '#8f4407'],
  ['#dce6fb', '#2c4fa8'],
  ['#f6e0ef', '#8a2f6b'],
  ['#e6eedb', '#4a6420'],
]
export function tint(name: string): { background: string; color: string } {
  let h = 0
  for (const c of name) h = (h * 31 + c.charCodeAt(0)) >>> 0
  const [background, color] = TINTS[h % TINTS.length]
  return { background, color }
}
