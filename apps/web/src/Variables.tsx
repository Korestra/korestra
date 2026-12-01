// SPDX-License-Identifier: Apache-2.0
import { secretField } from './ui'
import { useState, type ReactNode } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { apiFetch, problemOf } from './session'

/**
 * Project variables: set once
 * by a project admin, given to every command of the project — the chat's and
 * every custom agent's (an agent's own variable of the same name wins). A
 * secret is sealed and never shown again; saving it back untouched keeps it.
 */

interface VariableRow {
  name: string
  secret: boolean
  set: boolean
  value?: string
}

interface VariablesBody {
  variables: VariableRow[]
  can_manage: boolean
  hidden: string
}

interface Row {
  key: string
  name: string
  secret: boolean
  value: string
  wasHidden?: boolean
}

const rowsOf = (v?: VariableRow[]): Row[] =>
  (v ?? []).map((x, i) => ({ key: `v${i}-${x.name}`, name: x.name, secret: x.secret, value: x.value ?? '' }))

export interface VariablesProps {
  project?: string
  shared?: boolean
  endpoint?: string
  queryKey?: readonly unknown[]
  title?: string
  subtitle?: ReactNode
  testId?: string
  rowTestId?: string
}

export default function Variables({
  project = '',
  shared = false,
  endpoint = '/api/v1/variables',
  queryKey,
  title = 'Variables',
  subtitle,
  testId = 'variables',
  rowTestId = 'project-variable',
}: VariablesProps) {
  const resolvedKey = queryKey ?? ['variables', project]
  const client = useQueryClient()
  const q = useQuery({
    queryKey: resolvedKey,
    queryFn: async (): Promise<VariablesBody> => {
      const res = await apiFetch(endpoint)
      if (!res.ok) throw new Error(await problemOf(res))
      return res.json()
    },
    retry: false,
  })
  const [rows, setRows] = useState<Row[] | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [saved, setSaved] = useState(false)
  if (q.isPending) return <p className="muted small">Loading variables…</p>
  if (q.isError)
    return (
      <p className="alert" role="alert">
        {String(q.error.message)}
      </p>
    )
  const body = q.data
  const shown = rows ?? rowsOf(body.variables)
  const edit = (key: string, patch: Partial<Row>) => {
    setSaved(false)
    setRows(shown.map((r) => (r.key === key ? { ...r, ...patch } : r)))
  }

  const dirty = rows !== null

  async function save() {
    setError(null)
    setSaved(false)
    // A value without a name cannot be saved; a row with neither is just
    // an unused line.
    const nameless = shown.filter((r) => !r.name.trim() && r.value && r.value !== body.hidden)
    if (nameless.length > 0) {
      setError('Give every variable with a value a name (or remove the row).')
      return
    }
    const res = await apiFetch(endpoint, {
      method: 'PUT',
      body: JSON.stringify({
        variables: shown
          .filter((r) => r.name.trim())
          .map((r) => ({ name: r.name.trim(), secret: r.secret, value: r.value })),
      }),
    })
    if (!res.ok) {
      setError(await problemOf(res))
      return
    }
    const out = (await res.json()) as VariablesBody
    client.setQueryData(resolvedKey, out)
    setRows(null)
    setSaved(true)
  }

  return (
    <section className="card" style={{ marginTop: '1rem' }} data-testid={testId}>
      <div className="card-body">
        <h3 className="card-title">{title}</h3>
        <p className="muted small">
          {subtitle ?? (
            <>
              Every command of {shared ? 'this project' : 'every project on this machine'} gets these as{' '}
              <code>$NAME</code> — the chat&apos;s (each allowed by the person) and every custom agent&apos;s (an
              agent&apos;s own variable of the same name wins). The model is told the names, never a secret&apos;s
              value; a secret shows as <code>[secret NAME]</code> in anything a command prints.
            </>
          )}
        </p>
        {error && (
          <p className="alert" role="alert">
            {error}
          </p>
        )}
        {shown.length === 0 && <p className="empty small">No variable yet.</p>}
        <p className="hint small">An emptied value is removed when you save; Remove deletes the variable.</p>
        {!body.can_manage ? (
          <>
            {shown.length > 0 && (
              <p className="small" data-testid="variable-names">
                {shown.map((r) => `${r.name}${r.secret ? ' (secret)' : ''}`).join(', ')}
              </p>
            )}
            <p className="hint">Only a project admin sets variables.</p>
          </>
        ) : (
          <>
            {shown.map((r) => (
              <div className="var-row" key={r.key} data-testid={rowTestId}>
                <input
                  className="input"
                  aria-label="Variable name"
                  value={r.name}
                  placeholder="KUBE_CONTEXT"
                  onChange={(e) => edit(r.key, { name: e.target.value })}
                />
                <input
                  className="input"
                  aria-label={`Value of ${r.name || 'variable'}`}
                  type={r.secret ? 'password' : 'text'}
                  {...secretField(r.secret)}
                  value={r.value}
                  placeholder={r.wasHidden ? 'value removed on save' : 'value'}
                  onFocus={() => {
                    // A secret is never shown: typing replaces it.
                    if (r.value === body.hidden) edit(r.key, { value: '', wasHidden: true })
                  }}
                  onChange={(e) => edit(r.key, { value: e.target.value })}
                />
                {r.wasHidden && r.value === '' && (
                  <button
                    type="button"
                    className="btn btn-ghost btn-sm"
                    title="Keep the saved value"
                    onClick={() => edit(r.key, { value: body.hidden, wasHidden: false })}
                  >
                    Keep saved value
                  </button>
                )}
                <label className="checkbox small">
                  <input
                    type="checkbox"
                    checked={r.secret}
                    onChange={(e) => edit(r.key, { secret: e.target.checked })}
                  />{' '}
                  secret
                </label>
                <button
                  type="button"
                  className="btn btn-ghost btn-sm"
                  aria-label={`Remove ${r.name || 'variable'}`}
                  onClick={() => {
                    setSaved(false)
                    setRows(shown.filter((x) => x.key !== r.key))
                  }}
                >
                  Remove
                </button>
              </div>
            ))}
            <div className="row" style={{ marginTop: '0.5rem' }}>
              <button
                type="button"
                className="btn btn-ghost btn-sm"
                onClick={() => {
                  setSaved(false)
                  setRows([...shown, { key: `n${Date.now()}`, name: '', secret: true, value: '' }])
                }}
              >
                Add variable
              </button>
              <button
                type="button"
                className="btn btn-primary btn-sm"
                disabled={!dirty}
                onClick={() => void save()}
                data-testid="save-variables"
              >
                Save
              </button>
              {saved && <span className="small faint">Saved.</span>}
            </div>
          </>
        )}
      </div>
    </section>
  )
}
