// SPDX-License-Identifier: Apache-2.0
import { useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { FULL_ACCESS, useSelectedProject, useSelectedProjectRow } from './ProjectPicker'
import { Tabs } from './ui'
import { ProjectConnectors } from './Connectors'
import McpServers from './McpServers'
import Tools from './Tools'
import Variables from './Variables'
import { ProjectPart } from './Projects'
import { AgentFields, ModelFields, type Edits, type Effective, type ProjectSetting } from './SettingFields'
import { apiFetch, problemOf } from './session'
import { PRODUCT } from './product'
import { settingsTabsOf, text } from './registry'
import { ProjectMembers } from './ProjectMembers'
import SearchRagSettings from './SearchRagSettings'

export { SettingInput, type ProjectSetting } from './SettingFields'

// A project's model and agent knobs,
// and its connectors:
// which it uses and, in shared mode, the project's own login. Local mode:
// what this project sets for itself — logins are the install's, on the
// Connectors page. Laid out provider first, with
// the rarely changed under Advanced.

interface SettingsBody {
  project_id: string
  source: 'project' | 'local_project'
  editable: boolean
  settings: ProjectSetting[]
  effective?: Effective
}

/** The model (`section="model"`), the agent (`"agent"`), or both. */
export function SettingsForm({ project, section }: { project: string; section?: 'model' | 'agent' }) {
  const client = useQueryClient()
  const q = useQuery({
    queryKey: ['project-settings', project],
    queryFn: async (): Promise<SettingsBody> => {
      const res = await apiFetch(`/api/v1/projects/${project}/settings`)
      if (!res.ok) throw new Error(await problemOf(res))
      return res.json()
    },
    retry: false,
  })
  const [edits, setEdits] = useState<Edits>({})
  const [message, setMessage] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  // A new form after a save or a discard: the provider choice is read again.
  const [round, setRound] = useState(0)

  if (q.isPending) return <p className="muted small">Loading settings…</p>
  if (q.isError)
    return (
      <p className="alert" role="alert">
        {String(q.error.message)}
      </p>
    )
  const body = q.data
  const local = body.source === 'local_project'
  const changed = Object.keys(edits).length
  const showModel = section !== 'agent'
  const showAgent = section !== 'model'

  async function save() {
    setBusy(true)
    setMessage(null)
    try {
      const res = await apiFetch(`/api/v1/projects/${project}/settings`, {
        method: 'PUT',
        body: JSON.stringify({ settings: edits }),
      })
      if (!res.ok) {
        setMessage(await problemOf(res))
        return
      }
      setEdits({})
      setRound(round + 1)
      setMessage('Saved. New chats and agent runs of this project use them.')
      await client.invalidateQueries({ queryKey: ['project-settings', project] })
      await client.invalidateQueries({ queryKey: ['model-list', `/api/v1/projects/${project}/model/test`] })
    } catch (e) {
      setMessage(e instanceof Error ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }

  const fields = { settings: body.settings, edits, setEdits, editable: body.editable, local }
  return (
    <div data-testid="project-settings">
      {!showModel ? null : local ? (
        <p className="hint">
          The project&apos;s model and how its agent and chat work. Anything left empty uses the default. Which
          connectors this project uses is on the Connectors tab; their logins are on the Connectors page.
        </p>
      ) : !body.editable ? (
        <p className="notice small">Only this project&apos;s project admins change these. Secrets show as dots.</p>
      ) : (
        <p className="hint">
          Only this project uses them — not the server&apos;s environment, not another project. Secrets are sealed and
          shown as dots; leave a secret empty to keep it.
        </p>
      )}
      {showModel && (
        <section className="card" aria-label="Model">
          <div className="card-body stack">
            <ModelFields
              key={round}
              {...fields}
              scope="project"
              project={project}
              dirty={changed > 0}
              effective={body.effective}
            />
          </div>
        </section>
      )}
      {showAgent && (
        <section className="card" aria-label="Agent settings" style={{ marginTop: '1rem' }}>
          <div className="card-body stack">
            <h3 className="card-title">Agent and chat</h3>
            <AgentFields {...fields} />
          </div>
        </section>
      )}
      {body.editable && (
        <div className={`row settings-save${changed > 0 ? ' dirty' : ''}`}>
          {changed > 0 && (
            <span className="settings-save-what">
              {changed} unsaved {changed === 1 ? 'change' : 'changes'}
            </span>
          )}
          <button
            type="button"
            className="btn btn-primary"
            disabled={changed === 0 || busy}
            onClick={save}
            data-testid="save-settings"
          >
            Save {changed > 0 ? `(${changed})` : ''}
          </button>
          {changed > 0 && (
            <button
              type="button"
              className="btn btn-ghost"
              onClick={() => {
                setEdits({})
                setRound(round + 1)
              }}
            >
              Discard
            </button>
          )}
          {message && (
            <span className="hint" role="status">
              {message}
            </span>
          )}
        </div>
      )}
    </div>
  )
}

type SettingsTab = string
type AdvancedTab = string

/** Sidebar → Project settings: everything about how the project is set up.
 * */
export default function ProjectSettingsView({ shared }: { shared: boolean }) {
  const project = useSelectedProject()
  const row = useSelectedProjectRow()
  // The project admin sets everything; an organization admin without a role
  // in the project only grants roles.
  const access = row?.access ?? FULL_ACCESS
  const [chosen, setTab] = useState<SettingsTab>('general')
  const [advanced, setAdvanced] = useState<AdvancedTab>('variables')
  const tabs: Array<{ id: SettingsTab; label: string }> = [
    ...(access.manage
      ? [
          { id: 'general' as SettingsTab, label: 'General' },
          { id: 'model' as SettingsTab, label: 'Model' },
          { id: 'rag' as SettingsTab, label: 'Search & RAG' },
          { id: 'agent' as SettingsTab, label: 'Agent' },
          { id: 'connectors' as SettingsTab, label: 'Connectors' },
        ]
      : []),
    // The project's people and their roles, with sign-in.
    ...(shared && access.members ? [{ id: 'members' as SettingsTab, label: 'Members' }] : []),
    // Tabs another package registers, in their order.
    ...settingsTabsOf('top')
      .filter((t) => t.shown(shared, access))
      .map((t) => ({ id: t.id, label: t.label })),
    ...(access.manage ? [{ id: 'advanced' as SettingsTab, label: 'Advanced' }] : []),
    ...(access.sources ? [{ id: 'lifecycle' as SettingsTab, label: 'Archive or delete' }] : []),
  ]
  const tab: SettingsTab | null = tabs.some((t) => t.id === chosen) ? chosen : (tabs[0]?.id ?? null)
  const topRegistered = tab ? settingsTabsOf('top').find((t) => t.id === tab) : undefined
  // MCP servers and Tools are pages of their own without sign-in.
  const advancedRegistered = settingsTabsOf('advanced').filter((t) => t.shown(shared, access))
  const advancedTabs: Array<{ id: AdvancedTab; label: string }> = [
    { id: 'variables', label: 'Variables' },
    ...advancedRegistered.map((t) => ({ id: t.id, label: t.label })),
    ...(shared
      ? [
          { id: 'mcp' as AdvancedTab, label: 'MCP servers' },
          { id: 'tools' as AdvancedTab, label: 'Tools' },
        ]
      : []),
  ]
  return (
    <>
      <div className="page-head">
        <div>
          <h2 className="page-title">Settings</h2>
          <p className="page-sub">How {row ? row.name : 'the selected project'} runs: its model, connectors and people.</p>
        </div>
      </div>
      {!project ? (
        <p className="empty">{text('no-project', 'Set the project up first.')}</p>
      ) : tab === null ? (
        <p className="muted small">There are no project settings to change for your role.</p>
      ) : (
        <>
          <Tabs label="Project settings" tabs={tabs} current={tab} onChange={setTab} />
          {tab === 'general' && <ProjectPart key={project} part="about" />}
          {tab === 'model' && <SettingsForm key={project} project={project} section="model" />}
          {tab === 'rag' && <SearchRagSettings key={project} project={project} />}
          {tab === 'agent' && (
            <div key={project} className="stack">
              <p className="hint">Where {PRODUCT} looks is on Sources; the agent&apos;s schedule is on Agents.</p>
              <SettingsForm project={project} section="agent" />
            </div>
          )}
          {tab === 'connectors' && <ProjectConnectors key={project} project={project} />}
          {tab === 'members' && <ProjectMembers key={project} project={project} />}
          {topRegistered && <div key={project}>{topRegistered.render(project, shared)}</div>}
          {tab === 'lifecycle' && <ProjectPart key={project} part="lifecycle" />}
          {tab === 'advanced' && (
            <div key={project} className="stack">
              <Tabs label="Advanced settings" tabs={advancedTabs} current={advanced} onChange={setAdvanced} />
              {advanced === 'variables' && <Variables project={project} shared={shared} />}
              {advancedRegistered.find((t) => t.id === advanced)?.render(project, shared)}
              {advanced === 'mcp' && <McpServers shared={shared} />}
              {advanced === 'tools' && <Tools />}
            </div>
          )}
        </>
      )}
    </>
  )
}
