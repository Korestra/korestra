// SPDX-License-Identifier: Apache-2.0
import { useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { apiFetch, problemOf } from './session'
import { SECRET_FIELD } from './ui'

interface SignInApp {
  platform: string
  name: string
  client_id: string | null
  secret_set: boolean
  callback_url: string
  connectors: Array<{ id: string; name: string; scopes: string[]; register_at: string; docs: string }>
}

/** Organization → Sign-in apps (the server's administrator): the OAuth app
 *  behind each platform's Sign in buttons. */
export default function SignInApps() {
  const client = useQueryClient()
  const q = useQuery({
    queryKey: ['sign-in-apps'],
    queryFn: async () => {
      const res = await apiFetch('/api/v1/platform/sign-in-apps')
      if (!res.ok) throw new Error(await problemOf(res))
      return (await res.json()) as { apps: SignInApp[] }
    },
    retry: false,
  })
  const [ids, setIds] = useState<Record<string, string>>({})
  const [secrets, setSecrets] = useState<Record<string, string>>({})
  const [message, setMessage] = useState<string | null>(null)
  if (q.isPending) return <p className="muted small">Loading…</p>
  if (q.isError) return <p className="alert">{(q.error as Error).message}</p>
  return (
    <div className="stack" data-testid="sign-in-apps">
      <p className="muted small">
        One OAuth app per platform serves every Sign in button of this server. Register each with read-only scopes and
        the callback address shown, then paste its client id and secret here. Without one, a connector is connected
        with a token instead.
      </p>
      {message && (
        <p className="hint" role="status">
          {message}
        </p>
      )}
      {(q.data.apps ?? []).map((a) => (
        <section className="card" key={a.platform} aria-label={a.name}>
          <div className="card-body">
            <h3 className="card-title">
              {a.name} {a.client_id && <span className="pill ok">set</span>}
            </h3>
            <p className="small">
              Callback address: <code>{a.callback_url}</code>
            </p>
            {a.connectors.map((c) => (
              <p key={c.id} className="hint small">
                {c.name}: {c.register_at}. Scopes: <code>{c.scopes.join(' ')}</code>.{' '}
                <a href={c.docs} target="_blank" rel="noreferrer">
                  Documentation
                </a>
              </p>
            ))}
            <form
              className="row"
              onSubmit={async (e) => {
                e.preventDefault()
                const body: Record<string, string> = {}
                if (ids[a.platform] !== undefined) body.client_id = ids[a.platform]
                if (secrets[a.platform]) body.client_secret = secrets[a.platform]
                const res = await apiFetch(`/api/v1/platform/sign-in-apps/${a.platform}`, {
                  method: 'PUT',
                  body: JSON.stringify(body),
                })
                setMessage(res.ok ? `${a.name}: saved.` : await problemOf(res))
                setSecrets({ ...secrets, [a.platform]: '' })
                await client.invalidateQueries({ queryKey: ['sign-in-apps'] })
              }}
            >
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
            </form>
          </div>
        </section>
      ))}
    </div>
  )
}
