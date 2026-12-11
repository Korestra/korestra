// SPDX-License-Identifier: Apache-2.0
import { SECRET_FIELD, secretField } from './ui'
import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { apiFetch, problemOf } from './session'
import McpServers from './McpServers'
import { Slot, text } from './registry'
import { PRODUCT } from './product'

/**
 * Connectors.
 *
 * A connector is a kind of system Korestra reads — GitHub, Atlassian (Jira and
 * Confluence), Slack, Google Drive, Google Chat — through Korestra's own read-only
 * API calls. Each is connected by signing in with the platform (OAuth) or by
 * a token with the access written beside it. Local mode: the owner connects
 * the install once. Shared mode: a project admin connects the project's login
 * and turns connectors on per project; each person may connect their own.
 * Secrets are never shown back: only "set" and the account they belong to.
 */

export interface LoginState {
  connected: boolean
  how: 'oauth' | 'token' | 'service_account' | 'session' | 'bot' | null
  account: string | null
  site?: string | null
  bot?: boolean
  expires_at?: number | null
  /** A sign-in the platform no longer renews, and why. */
  expired?: string | null
}

export interface TokenField {
  name: string
  label: string
  help: string
  secret: boolean
  holders: string
  set: boolean
  value: string | null
}

export interface SignIn {
  platform: string
  available: boolean
  app_from: string | null
  scopes: string[]
  register_at: string
  docs: string
  callback_path: string
}

export interface ConnectorView {
  id: string
  name: string
  about: string
  private: string
  token_help: string
  login: LoginState
  fields?: TokenField[]
  sign_in?: SignIn | null
  missing?: string[]
  /** Project view. */
  enabled?: boolean
  /** What another package adds. */
  [more: string]: unknown
}

export interface AppView {
  platform: string
  name: string
  client_id: string | null
  secret_set: boolean
  in_use_from: string | null
  callback_path: string
}

type Holder = 'install' | 'person' | 'project'

const HOW: Record<string, string> = {
  oauth: 'Signed in',
  token: 'Connected with a token',
  service_account: 'Connected with a service account',
  session: 'Connected with a browser session',
  bot: 'Connected with a bot token',
}

export function loginLine(l: LoginState | undefined): string {
  if (!l || !l.connected) return l?.expired ? 'Sign-in expired — sign in again' : 'Not connected'
  const how = l.how ? (HOW[l.how] ?? `Connected with ${l.how}`) : 'Connected'
  const who = l.account ? ` as ${l.account}` : ''
  const site = l.site ? ` · ${l.site}` : ''
  return `${how}${who}${site}`
}

/** Where a platform calls back for a sign-in started on this page. */
export function callbackUrl(path: string, platform: string): string {
  const origin = window.location.origin
  if (platform === 'slack' && /^http:\/\/(127\.0\.0\.1|localhost):/.test(origin)) {
    return `http://localhost:${window.location.port}${path}`
  }
  return `${origin}${path}`
}

function paths(holder: Holder, id: string, project?: string) {
  if (holder === 'project') {
    const base = `/api/v1/projects/${project}/connectors/${id}`
    return { save: base, test: `${base}/test`, disconnect: `${base}/login` }
  }
  return { save: `/api/v1/connectors/${id}`, test: `/api/v1/connectors/${id}/test`, disconnect: `/api/v1/connectors/${id}` }
}

/** One connector's login: sign in, or a token; Test; Disconnect. */
export function ConnectorLogin({
  c,
  holder,
  project,
  queryKey,
}: {
  c: ConnectorView
  holder: Holder
  project?: string
  queryKey: unknown[]
}) {
  const client = useQueryClient()
  const [values, setValues] = useState<Record<string, string>>({})
  const [open, setOpen] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [note, setNote] = useState<string | null>(null)
  const [test, setTest] = useState<{ ok: boolean; said: string; fix?: string } | null>(null)
  const [confirmDisconnect, setConfirmDisconnect] = useState(false)
  const p = paths(holder, c.id, project)
  const refresh = () => client.invalidateQueries({ queryKey })

  const save = useMutation({
    mutationFn: async () => {
      const body: Record<string, string> = {}
      for (const [k, v] of Object.entries(values)) if (v.trim()) body[k] = v.trim()
      const res = await apiFetch(p.save, { method: 'PUT', body: JSON.stringify({ values: body }) })
      if (!res.ok) throw new Error(await problemOf(res))
    },
    onSuccess: () => {
      setError(null)
      setValues({})
      // Saved is not working: what was saved is tried at once.
      setNote('Saved. Testing it…')
      setTest(null)
      void refresh()
      runTest.mutate()
    },
    onError: (e: Error) => setError(e.message),
  })
  const runTest = useMutation({
    mutationFn: async () => {
      const res = await apiFetch(p.test, { method: 'POST' })
      if (!res.ok) throw new Error(await problemOf(res))
      return res.json()
    },
    onSuccess: (t) => {
      setError(null)
      setTest(t)
      setNote((n) => (n === 'Saved. Testing it…' ? 'Saved.' : n))
    },
    onError: (e: Error) => setError(e.message),
  })
  const disconnect = useMutation({
    mutationFn: async () => {
      const res = await apiFetch(p.disconnect, { method: 'DELETE' })
      if (!res.ok) throw new Error(await problemOf(res))
    },
    onSuccess: () => {
      setTest(null)
      setConfirmDisconnect(false)
      setNote('Disconnected.')
      void refresh()
    },
    onError: (e: Error) => setError(e.message),
  })
  const signIn = useMutation({
    mutationFn: async () => {
      const body: Record<string, unknown> = { origin: window.location.origin }
      if (holder === 'project') Object.assign(body, { for: 'project', project })
      if (holder === 'person') body.for = 'me'
      const res = await apiFetch(`/api/v1/connectors/${c.id}/oauth/start`, {
        method: 'POST',
        body: JSON.stringify(body),
      })
      if (!res.ok) throw new Error(await problemOf(res))
      const out = await res.json()
      return out.authorize_url as string
    },
    onSuccess: (url) => {
      setNote('Finish signing in in the new tab, then come back and refresh.')
      window.open(url, '_blank', 'noopener')
    },
    onError: (e: Error) => setError(e.message),
  })

  const fields = c.fields ?? []
  const signInLabel = c.sign_in ? `Sign in with ${c.sign_in.platform === 'google' ? 'Google' : c.name.split(' (')[0]}` : null
  // A sign-in button that cannot work is not shown; the token form is the way.
  // Who can set the sign-in
  // app up is told: the owner (local), the Korestra administrator (shared).
  const canSignIn = !!c.sign_in?.available
  const platformAdmin = (client.getQueryData(['me']) as { account?: { platform_admin?: boolean } } | undefined)
    ?.account?.platform_admin
  return (
    <div data-testid={`connector-login-${c.id}`}>
      <p className="small" data-testid={`connector-state-${c.id}`}>
        <span className={`pill ${c.login.connected && test?.ok !== false ? 'ok' : 'degraded'}`}>
          <span className="dot" />
          {loginLine(c.login)}
          {c.login.connected && test?.ok === false ? ' — refused at the last test' : ''}
        </span>
      </p>
      {!c.login.connected && c.login.expired && (
        <p className="small notice" data-testid={`connector-expired-${c.id}`}>
          The sign-in {c.login.expired.replace(/^the sign-in /, '')}.
        </p>
      )}
      {c.missing && c.missing.length > 0 && (
        <p className="small notice" data-testid={`connector-missing-${c.id}`}>
          Stored, but cannot be opened here ({c.missing.join(', ')}): set it again, or move an earlier
          keychain value once with <code>korestra connector import-keychain</code>.
        </p>
      )}
      {error && (
        <div role="alert" className="alert" data-testid={`connector-error-${c.id}`}>
          {error}
        </div>
      )}
      <div className="row" style={{ marginTop: '0.5rem' }}>
        {c.sign_in && canSignIn && (
          <button
            type="button"
            className="btn btn-primary btn-sm"
            disabled={signIn.isPending}
            onClick={() => signIn.mutate()}
            data-testid={`connector-sign-in-${c.id}`}
          >
            {signInLabel}
          </button>
        )}
        {fields.length > 0 && (
          <button
            type="button"
            className={`btn btn-sm${canSignIn ? '' : ' btn-primary'}`}
            onClick={() => setOpen(!open)}
            aria-expanded={open}
          >
            {open ? 'Hide token form' : canSignIn ? 'Use a token instead' : 'Connect with a token'}
          </button>
        )}
        <button
          type="button"
          className="btn btn-sm"
          onClick={() => runTest.mutate()}
          disabled={runTest.isPending}
          data-testid={`connector-test-${c.id}`}
        >
          {runTest.isPending ? 'Testing…' : 'Test'}
        </button>
        {c.login.connected && !confirmDisconnect && (
          <button
            type="button"
            className="btn btn-ghost btn-sm"
            onClick={() => setConfirmDisconnect(true)}
            data-testid={`connector-disconnect-${c.id}`}
          >
            Disconnect
          </button>
        )}
      </div>
      {c.login.connected && confirmDisconnect && (
        <div className="row notice small" role="group" data-testid={`connector-disconnect-confirm-${c.id}`}>
          <span>Disconnect this login? What reads with it stops until it is connected again.</span>
          <button
            type="button"
            className="btn btn-danger btn-sm"
            onClick={() => disconnect.mutate()}
            disabled={disconnect.isPending}
            data-testid={`connector-disconnect-yes-${c.id}`}
          >
            {disconnect.isPending ? 'Disconnecting…' : 'Disconnect'}
          </button>
          <button type="button" className="btn btn-ghost btn-sm" onClick={() => setConfirmDisconnect(false)}>
            Keep it
          </button>
        </div>
      )}
      {c.sign_in && !canSignIn && holder === 'install' && (
        <p className="hint small" data-testid={`connector-no-app-${c.id}`}>
          To offer Sign in, set your own OAuth app for this platform under Your OAuth apps below.
        </p>
      )}
      {c.sign_in && !canSignIn && holder !== 'install' && platformAdmin && (
        <Slot name="connector-login.no-app" connector={c.id} />
      )}
      {test && (
        <p className="small" role="status" data-testid={`connector-test-result-${c.id}`}>
          {test.ok ? 'OK — ' : 'Failed — '}
          {test.said}
          {test.fix && <span className="faint"> What to do: {test.fix}</span>}
        </p>
      )}
      {note && !error && (
        <p className="hint small" role="status">
          {note}
        </p>
      )}
      {open && (
        <form
          onSubmit={(e) => {
            e.preventDefault()
            save.mutate()
          }}
          data-testid={`connector-token-form-${c.id}`}
        >
          <p className="hint small">{c.token_help}</p>
          {fields.map((f) => (
            <label key={f.name} className="field">
              <span className="label">
                {f.label} {f.set && <span className="pill ok">set</span>}
              </span>
              <input
                className="input"
                type={f.secret ? 'password' : 'text'}
                {...secretField(f.secret)}
                aria-label={`${c.name}: ${f.label}`}
                placeholder={f.set ? (f.secret ? '•••••••• (leave empty to keep)' : (f.value ?? '')) : ''}
                value={values[f.name] ?? ''}
                onChange={(e) => setValues({ ...values, [f.name]: e.target.value })}
              />
              <span className="hint">{f.help}</span>
            </label>
          ))}
          <Slot name="connector-login.note" connector={c.id} />
          <button type="submit" className="btn btn-primary btn-sm" disabled={save.isPending}>
            {save.isPending ? 'Saving…' : 'Save'}
          </button>
        </form>
      )}
    </div>
  )
}

export function ConnectorCard({
  c,
  holder,
  project,
  queryKey,
}: {
  c: ConnectorView
  holder: Holder
  project?: string
  queryKey: unknown[]
}) {
  return (
    <section className="card" data-testid={`connector-${c.id}`} aria-label={c.name}>
      <div className="card-header">
        <div>
          <h3 className="card-title">{c.name}</h3>
          <p className="card-sub">{c.about}</p>
          {c.private && (
            <p className="hint small">
              Its {c.private} are private: {text('connectors.private', 'read only in a chat of the person whose login reads them')}
              {c.id === 'slack'
                ? ' — and by a project’s scheduled agent when the project turns DMs on, each conversation once.'
                : '.'}
            </p>
          )}
        </div>
      </div>
      <div className="card-body">
        <ConnectorLogin c={c} holder={holder} project={project} queryKey={queryKey} />
      </div>
    </section>
  )
}

/** Local mode: the owner's own OAuth apps, one per platform. */
function OAuthApps({ apps }: { apps: AppView[] }) {
  const client = useQueryClient()
  const [ids, setIds] = useState<Record<string, string>>({})
  const [secrets, setSecrets] = useState<Record<string, string>>({})
  const [message, setMessage] = useState<string | null>(null)
  return (
    <section className="card" aria-label="Your OAuth apps" data-testid="oauth-apps">
      <div className="card-header">
        <div>
          <h3 className="card-title">Your OAuth apps</h3>
          <p className="card-sub">
            For the Sign in buttons: register an app on each platform (read-only scopes), add the
            callback address shown, and paste its client id and secret here.
          </p>
        </div>
      </div>
      <div className="card-body">
        {message && (
          <p className="hint" role="status">
            {message}
          </p>
        )}
        {apps.map((a) => (
          <form
            key={a.platform}
            className="field"
            data-testid={`oauth-app-${a.platform}`}
            onSubmit={async (e) => {
              e.preventDefault()
              const body: Record<string, string> = {}
              if (ids[a.platform] !== undefined) body.client_id = ids[a.platform]
              if (secrets[a.platform]) body.client_secret = secrets[a.platform]
              const res = await apiFetch(`/api/v1/connectors/apps/${a.platform}`, {
                method: 'PUT',
                body: JSON.stringify(body),
              })
              setMessage(res.ok ? `${a.name}: saved.` : await problemOf(res))
              setSecrets({ ...secrets, [a.platform]: '' })
              await client.invalidateQueries({ queryKey: ['connectors'] })
            }}
          >
            <span className="label">
              {a.name}{' '}
              {a.in_use_from && <span className="pill ok">in use (from {a.in_use_from})</span>}
            </span>
            <div className="row">
              <input
                className="input"
                aria-label={`${a.name} client id`}
                placeholder="Client id"
                value={ids[a.platform] ?? a.client_id ?? ''}
                onChange={(e) => setIds({ ...ids, [a.platform]: e.target.value })}
              />
              <input
                className="input"
                type="password"
                {...SECRET_FIELD}
                aria-label={`${a.name} client secret`}
                placeholder={a.secret_set ? '•••••••• (leave empty to keep)' : 'Client secret'}
                value={secrets[a.platform] ?? ''}
                onChange={(e) => setSecrets({ ...secrets, [a.platform]: e.target.value })}
              />
              <button type="submit" className="btn btn-sm">
                Save
              </button>
            </div>
            <span className="hint">
              Callback address: <code>{callbackUrl(a.callback_path, a.platform)}</code>
            </span>
          </form>
        ))}
      </div>
    </section>
  )
}

export async function fetchConnectors() {
  const res = await apiFetch('/api/v1/connectors')
  if (!res.ok) throw new Error(await problemOf(res))
  return (await res.json()) as { mode: 'local' | 'shared'; connectors: ConnectorView[]; apps?: AppView[] }
}

/** Sidebar → Connectors. */
export default function Connectors() {
  const q = useQuery({ queryKey: ['connectors'], queryFn: fetchConnectors, retry: false })
  const shared = q.data?.mode === 'shared'
  return (
    <>
      <div className="page-head">
        <h2 className="page-title">{shared ? 'Your connectors' : 'Connectors'}</h2>
        <p className="page-sub">
          {shared
            ? text('connectors.page.team', `The systems ${PRODUCT} reads. Which connectors a project uses, and the project’s own login, are on Settings → Connectors.`)
            : `The systems ${PRODUCT} reads — through its own read-only API calls. Sign in with each platform, or use a token with the access written beside it. Logins are sealed in ${PRODUCT}’s database. Which connectors a project uses is on Settings → Connectors.`}
        </p>
      </div>
      {q.isPending && <p className="muted small">Loading connectors…</p>}
      {q.isError && (
        <div role="alert" className="alert" data-testid="connectors-error">
          {(q.error as Error).message}
        </div>
      )}
      {q.data?.connectors?.map((c) => (
        <ConnectorCard key={c.id} c={c} holder={shared ? 'person' : 'install'} queryKey={['connectors']} />
      ))}
      {!shared && q.data?.apps && <OAuthApps apps={q.data.apps} />}
      {!shared && q.data && (
        <>
          <Slot name="connectors.install" />
          <McpServers />
        </>
      )}
    </>
  )
}

/** Settings → Connectors: on/off, and (shared) the project's login. */
export function ProjectConnectors({ project }: { project: string }) {
  const client = useQueryClient()
  const key = ['project-connectors', project]
  const q = useQuery({
    queryKey: key,
    queryFn: async () => {
      const res = await apiFetch(`/api/v1/projects/${project}/connectors`)
      if (!res.ok) throw new Error(await problemOf(res))
      return (await res.json()) as { mode: 'local' | 'shared'; editable: boolean; connectors: ConnectorView[] }
    },
    retry: false,
  })
  const [error, setError] = useState<string | null>(null)
  const put = async (id: string, body: Record<string, unknown>) => {
    setError(null)
    const res = await apiFetch(`/api/v1/projects/${project}/connectors/${id}`, {
      method: 'PUT',
      body: JSON.stringify(body),
    })
    if (!res.ok) setError(await problemOf(res))
    await client.invalidateQueries({ queryKey: key })
  }
  if (q.isPending) return <p className="muted small">Loading…</p>
  if (q.isError) return <p className="alert">{(q.error as Error).message}</p>
  const shared = q.data.mode === 'shared'
  return (
    <div data-testid="project-connectors">
      <p className="muted small">
        A project reads only the connectors it turns on. Adding a link of a kind turns its connector on.
        {shared
          ? text(
              'project-connectors.team',
              ' The project’s own work and every member’s questions read with the project’s login below.',
            )
          : ' Every project reads with the logins on the Connectors page.'}
      </p>
      {error && <p className="alert">{error}</p>}
      {(q.data.connectors ?? []).map((c) => (
        <section className="card" key={c.id} data-testid={`project-connector-${c.id}`} aria-label={c.name}>
          <div className="card-header">
            <div>
              <h3 className="card-title">{c.name}</h3>
              <p className="card-sub">{c.about}</p>
            </div>
            <label className="row small">
              <input
                type="checkbox"
                checked={!!c.enabled}
                disabled={!q.data.editable}
                aria-label={`Use ${c.name} in this project`}
                onChange={(e) => void put(c.id, { enabled: e.target.checked })}
              />
              On
            </label>
          </div>
          {c.enabled && (
            <div className="card-body">
              {shared && q.data.editable && c.fields ? (
                <>
                  <p className="label">The project’s login</p>
                  <ConnectorLogin c={c} holder="project" project={project} queryKey={key} />
                  <Slot name="project-connector.after-login" c={c} put={put} />
                </>
              ) : (
                <p className="small">
                  {shared ? 'The project’s login: ' : 'The install’s login: '}
                  {loginLine(c.login)}
                  {!shared && ' — change it on the Connectors page.'}
                </p>
              )}
              {shared && <Slot name="project-connector.after" c={c} />}
            </div>
          )}
        </section>
      ))}
    </div>
  )
}
