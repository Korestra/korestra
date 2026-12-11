// SPDX-License-Identifier: Apache-2.0
import { Fragment, useEffect, useState, type FormEvent } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { accountSectionsOf, phrase, signInMethodsOf, Slot } from './registry'
import {
  acceptInvite,
  apiFetch,
  clearBootstrapFragment,
  problemOf,
  resetPassword,
  setUp,
  signInWithPassword,
  signUp,
} from './session'
import { PRODUCT } from './product'
import { setView } from './nav'

// Shared mode's accounts: people sign in with an email and a password and
// accept invitations.

export interface AuthConfig {
  mode: 'shared'
  self_signup: boolean
  min_password_chars: number
  /** Nobody has an account yet: the setup screen makes the administrator. */
  setup_required?: boolean
  /** The program's name as it is run, for the commands a screen names. */
  program?: string
  /** What another package adds to the answer. */
  [more: string]: unknown
}

export interface Me {
  mode: 'shared'
  account: {
    id: string
    email: string
    display_name: string | null
    platform_admin: boolean
    has_password: boolean
  }
  orgs: Array<{ id: string; name: string; slug: string; role: string; suspended: boolean }>
  current_org: { id: string; name: string; slug: string; suspended: boolean } | null
  role: 'owner' | 'admin' | 'member' | null
  principal_id: string | null
  /** What another package adds to the answer. */
  [more: string]: unknown
}

export async function fetchAuthConfig(): Promise<AuthConfig> {
  const res = await fetch('/api/v1/auth/config')
  if (!res.ok) throw new Error(`config: ${res.status}`)
  return res.json()
}

export async function fetchMe(): Promise<Me> {
  const res = await apiFetch('/api/v1/auth/me')
  if (!res.ok) throw new Error(await problemOf(res))
  return res.json()
}

export function useMe() {
  return useQuery({ queryKey: ['me'], queryFn: fetchMe, retry: false })
}

/** Sign-in, invitation and reset pages: the form beside what Korestra does. */
function Centered({ children, testid }: { children: React.ReactNode; testid: string }) {
  return (
    <div className="auth-shell">
      <section className="auth-side">
        <div className="brand">
          <div className="brand-mark" aria-hidden="true">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth={2.2} strokeLinecap="round" strokeLinejoin="round">
              <path d="M12 3 3 8l9 5 9-5zM3 13l9 5 9-5" />
            </svg>
          </div>
          <span className="brand-title">{PRODUCT}</span>
        </div>
        <main className="auth-form" data-testid={testid}>
          {children}
        </main>
      </section>
      <aside className="auth-aside" aria-hidden="true">
        <div className="auth-preview">
          <div className="auth-q">When does settlement run now?</div>
          <div className="auth-answer">
            <p>
              Daily at <b>04:00 UTC</b>. It moved from 02:00 when the bank changed its cut-off.
              <span className="cite">1</span>
              <span className="cite">2</span>
            </p>
            <p className="faint small">Runbooks · Settlement and PAY-1182</p>
          </div>
          <div className="auth-note">
            <span className="icon-tile ok">
              <svg className="icon" viewBox="0 0 24 24">
                <path d="M20 6 9 17l-5-5" />
              </svg>
            </span>
            <span>
              <b>Memory updated</b>
              <br />
              <span className="faint small">Six statements added from three sources</span>
            </span>
          </div>
          <p className="auth-line">What your project knows, with the evidence for every answer.</p>
        </div>
      </aside>
    </div>
  )
}

export function Field(props: {
  label: string
  type?: string
  value: string
  onChange: (v: string) => void
  autoComplete?: string
  required?: boolean
  placeholder?: string
  readOnly?: boolean
}) {
  return (
    <label className="field">
      <span className="label">{props.label}</span>
      <input
        className="input"
        type={props.type ?? 'text'}
        value={props.value}
        required={props.required}
        readOnly={props.readOnly}
        autoComplete={props.autoComplete}
        placeholder={props.placeholder}
        onChange={(e) => props.onChange(e.target.value)}
      />
    </label>
  )
}

/** The first start of a shared deployment: the administrator's account and
 *  the organization's name, with the setup code the server printed. Then the
 *  first project is set up. */
export function SetupScreen({ config, onDone }: { config?: AuthConfig; onDone: () => void }) {
  const [code, setCode] = useState('')
  const [name, setName] = useState('')
  const [email, setEmail] = useState('')
  const [password, setPassword] = useState('')
  const [orgName, setOrgName] = useState('')
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  async function submit(e: FormEvent) {
    e.preventDefault()
    setError(null)
    setBusy(true)
    try {
      await setUp({
        setup_code: code,
        email,
        password,
        name: name || undefined,
        org_name: orgName || undefined,
      })
      // The first project is the next step.
      setView('projects')
      onDone()
    } catch (err) {
      setError(String((err as Error).message ?? err))
    } finally {
      setBusy(false)
    }
  }
  return (
    <Centered testid="setup">
      <h1 className="page-title">Set up {PRODUCT}</h1>
      <p className="muted auth-sub">
        Nobody has an account yet. Create the administrator&apos;s account; next you set up the first project.
      </p>
      <form onSubmit={submit}>
        <Field
          label="Setup code"
          value={code}
          onChange={setCode}
          autoComplete="off"
          required
          placeholder="XXXX-XXXX-XXXX"
        />
        <p className="hint">
          Printed where the server was started, and in its log (<code>{config?.program ?? 'korestra'} logs</code>). It
          works once.
        </p>
        <Field label="Organization name" value={orgName} onChange={setOrgName} placeholder="My organization" />
        <Field label="Your name" value={name} onChange={setName} autoComplete="name" />
        <Field label="Email" type="email" value={email} onChange={setEmail} autoComplete="email" required />
        <Field
          label="Password"
          type="password"
          value={password}
          onChange={setPassword}
          autoComplete="new-password"
          required
        />
        <p className="hint">At least {config?.min_password_chars ?? 10} characters.</p>
        {error && (
          <p role="alert" className="alert" data-testid="setup-error">
            {error}
          </p>
        )}
        <button type="submit" className="btn btn-primary" disabled={busy} data-testid="setup-submit">
          Create the administrator
        </button>
      </form>
    </Centered>
  )
}

/** The sign-in page of a shared deployment; the setup screen while nobody
 *  has an account. */
export function SignInScreen({ onSignedIn }: { onSignedIn: () => void }) {
  const config = useQuery({ queryKey: ['auth-config'], queryFn: fetchAuthConfig, retry: false })
  if (config.data?.setup_required) return <SetupScreen config={config.data} onDone={onSignedIn} />
  return <PasswordSignIn config={config.data} onSignedIn={onSignedIn} />
}

function PasswordSignIn({ config: configData, onSignedIn }: { config?: AuthConfig; onSignedIn: () => void }) {
  const config = { data: configData }
  // `password`, `signup`, or another way to sign in that is registered.
  const [mode, setMode] = useState<string>('password')
  const [email, setEmail] = useState('')
  const [password, setPassword] = useState('')
  const [name, setName] = useState('')
  // What fields another package adds to sign-up hold.
  const [more, setMore] = useState<Record<string, string>>({})
  // A way to sign in that could not start comes back here with its reason.
  const [error, setError] = useState<string | null>(() => {
    for (const m of signInMethodsOf()) {
      const said = m.arrivedWith?.()
      if (said) return said
    }
    return null
  })
  const other = signInMethodsOf().find((m) => m.id === mode)
  const [busy, setBusy] = useState(false)

  async function submit(e: FormEvent) {
    e.preventDefault()
    setError(null)
    setBusy(true)
    try {
      if (mode === 'signup') {
        await signUp({ ...more, email, password, name: name || undefined })
      } else {
        await signInWithPassword(email, password)
      }
      onSignedIn()
    } catch (err) {
      setError(String((err as Error).message ?? err))
    } finally {
      setBusy(false)
    }
  }

  return (
    <Centered testid="sign-in">
      <h1 className="page-title">{mode === 'signup' ? 'Create your account' : `Sign in to ${PRODUCT}`}</h1>
      <p className="muted auth-sub">
        {mode === 'signup' ? 'Join your organization’s project memory.' : 'Welcome back. Use the account your organization gave you.'}
      </p>
      {other ? (
        other.render()
      ) : (
        <form onSubmit={submit}>
          {mode === 'signup' && <Field label="Your name" value={name} onChange={setName} autoComplete="name" />}
          <Field label="Email" type="email" value={email} onChange={setEmail} autoComplete="email" required />
          <Field
            label="Password"
            type="password"
            value={password}
            onChange={setPassword}
            autoComplete={mode === 'signup' ? 'new-password' : 'current-password'}
            required
          />
          {mode === 'signup' && <Slot name="sign-up.fields" config={config.data} values={more} onChange={setMore} />}
          {mode === 'signup' && (
            <p className="hint">
              At least {config.data?.min_password_chars ?? 10} characters.
              {phrase('sign-up.joins', config.data, () => ' You join this organization and its project.')}
            </p>
          )}
          {error && (
            <p role="alert" className="alert" data-testid="sign-in-error">
              {error}
            </p>
          )}
          <button type="submit" className="btn btn-primary" disabled={busy} data-testid="sign-in-submit">
            {mode === 'signup' ? 'Create account' : 'Sign in'}
          </button>
        </form>
      )}
      <div className="row" style={{ marginTop: '1rem', gap: '0.75rem' }}>
        {mode !== 'password' && (
          <button type="button" className="btn btn-ghost" onClick={() => setMode('password')}>
            Sign in with a password
          </button>
        )}
        {signInMethodsOf()
          .filter((m) => m.id !== mode && m.offered(config.data))
          .map((m) => (
            <button key={m.id} type="button" className="btn btn-ghost" onClick={() => setMode(m.id)}>
              {m.button}
            </button>
          ))}
        {mode !== 'signup' && config.data?.self_signup && (
          <button type="button" className="btn btn-ghost" data-testid="go-signup" onClick={() => setMode('signup')}>
            Create an account
          </button>
        )}
      </div>
      <p className="hint" style={{ marginBottom: 0 }}>
        Forgot your password? Ask your organization&apos;s administrator for a reset link.
      </p>
    </Centered>
  )
}

interface InviteInfo {
  org: { name: string; slug: string }
  role: string
  email: string | null
  project_role: string | null
  /** The project the invitation names. */
  project_name?: string | null
  account_exists: boolean
  min_password_chars: number
}

/** `#invite=…`: join an organization. */
export function InviteScreen({ token, signedIn, onDone }: { token: string; signedIn: boolean; onDone: () => void }) {
  const info = useQuery({
    queryKey: ['invite', token],
    queryFn: async (): Promise<InviteInfo> => {
      const res = await fetch(`/api/v1/auth/invite/${encodeURIComponent(token)}`)
      if (!res.ok) throw new Error(await problemOf(res))
      return res.json()
    },
    retry: false,
  })
  const [email, setEmail] = useState('')
  const [password, setPassword] = useState('')
  const [name, setName] = useState('')
  const [error, setError] = useState<string | null>(null)
  useEffect(() => {
    if (info.data?.email) setEmail(info.data.email)
  }, [info.data?.email])

  async function accept(e: FormEvent) {
    e.preventDefault()
    setError(null)
    try {
      await acceptInvite(token, signedIn ? {} : { email, password, name: name || undefined })
      clearBootstrapFragment()
      onDone()
    } catch (err) {
      setError(String((err as Error).message ?? err))
    }
  }

  if (info.isPending) return <Centered testid="invite">Checking the invitation…</Centered>
  if (info.isError)
    return (
      <Centered testid="invite">
        <h1 className="page-title">Invitation closed</h1>
        <p className="muted">{String(info.error.message)}</p>
        <button
          type="button"
          className="btn"
          onClick={() => {
            clearBootstrapFragment()
            onDone()
          }}
        >
          Go to sign-in
        </button>
      </Centered>
    )
  const i = info.data
  const existing = i.account_exists && !signedIn
  return (
    <Centered testid="invite">
      <h1 className="page-title">Join {i.org.name}</h1>
      <p className="muted">
        You are invited as <strong>{i.role}</strong>
        {i.project_role
          ? `, with the ${i.project_role.replace('_', ' ')} role in ${i.project_name ? `the project ${i.project_name}` : 'a project'}`
          : ''}
        .
      </p>
      <form onSubmit={accept}>
        {!signedIn && (
          <>
            {!existing && <Field label="Your name" value={name} onChange={setName} autoComplete="name" />}
            <Field
              label="Email"
              type="email"
              value={email}
              onChange={setEmail}
              required
              autoComplete="email"
              readOnly={!!i.email}
            />
            {i.email && <p className="hint small">This invitation is for this address only.</p>}
            <Field
              label={existing ? 'Your password' : 'Choose a password'}
              type="password"
              value={password}
              onChange={setPassword}
              required
              autoComplete={existing ? 'current-password' : 'new-password'}
            />
            {!existing && <p className="hint">At least {i.min_password_chars} characters.</p>}
          </>
        )}
        {error && (
          <p role="alert" className="alert">
            {error}
          </p>
        )}
        <button type="submit" className="btn btn-primary" data-testid="accept-invite">
          {signedIn ? 'Join with my account' : existing ? 'Sign in and join' : 'Create account and join'}
        </button>
      </form>
    </Centered>
  )
}

/** `#reset=…`: choose a new password. */
export function ResetScreen({ token, onDone }: { token: string; onDone: () => void }) {
  const info = useQuery({
    queryKey: ['reset', token],
    queryFn: async (): Promise<{ email: string; min_password_chars: number }> => {
      const res = await fetch(`/api/v1/auth/reset/${encodeURIComponent(token)}`)
      if (!res.ok) throw new Error(await problemOf(res))
      return res.json()
    },
    retry: false,
  })
  const [password, setPassword] = useState('')
  const [error, setError] = useState<string | null>(null)
  const [done, setDone] = useState(false)
  if (info.isPending) return <Centered testid="reset">Checking the link…</Centered>
  if (info.isError)
    return (
      <Centered testid="reset">
        <h1 className="page-title">Reset link closed</h1>
        <p className="muted">{String(info.error.message)}</p>
        <button
          type="button"
          className="btn"
          onClick={() => {
            clearBootstrapFragment()
            onDone()
          }}
        >
          Go to sign-in
        </button>
      </Centered>
    )
  return (
    <Centered testid="reset">
      <h1 className="page-title">New password for {info.data.email}</h1>
      {done ? (
        <>
          <p className="muted">Your password is changed. Every earlier sign-in has ended.</p>
          <button
            type="button"
            className="btn btn-primary"
            onClick={() => {
              clearBootstrapFragment()
              onDone()
            }}
          >
            Sign in
          </button>
        </>
      ) : (
        <form
          onSubmit={async (e) => {
            e.preventDefault()
            setError(null)
            try {
              await resetPassword(token, password)
              setDone(true)
            } catch (err) {
              setError(String((err as Error).message ?? err))
            }
          }}
        >
          <Field
            label="New password"
            type="password"
            value={password}
            onChange={setPassword}
            required
            autoComplete="new-password"
          />
          <p className="hint">At least {info.data.min_password_chars} characters.</p>
          {error && (
            <p role="alert" className="alert">
              {error}
            </p>
          )}
          <button type="submit" className="btn btn-primary">
            Set password
          </button>
        </form>
      )}
    </Centered>
  )
}

export function AccountView({ me }: { me: Me }) {
  const queryClient = useQueryClient()
  const [current, setCurrent] = useState('')
  const [next, setNext] = useState('')
  const [message, setMessage] = useState<string | null>(null)
  return (
    <>
      <div className="page-head">
        <h2 className="page-title">Account</h2>
        <p className="page-sub">
          {me.account.display_name ? `${me.account.display_name} · ` : ''}
          {me.account.email}
          {me.account.platform_admin ? ` · ${PRODUCT} administrator` : ''}
        </p>
      </div>
      <section className="card">
        <div className="card-body">
          <h3 className="card-title">Password</h3>
          <form
            onSubmit={async (e) => {
              e.preventDefault()
              setMessage(null)
              const res = await apiFetch('/api/v1/auth/password', {
                method: 'POST',
                body: JSON.stringify({ current, new: next }),
              })
              if (!res.ok) {
                setMessage(await problemOf(res))
                return
              }
              setCurrent('')
              setNext('')
              setMessage('Changed. Your other sign-ins have ended.')
              await queryClient.invalidateQueries({ queryKey: ['me'] })
            }}
          >
            {me.account.has_password && (
              <Field
                label="Current password"
                type="password"
                value={current}
                onChange={setCurrent}
                autoComplete="current-password"
                required
              />
            )}
            <Field
              label="New password"
              type="password"
              value={next}
              onChange={setNext}
              autoComplete="new-password"
              required
            />
            <button type="submit" className="btn btn-primary">
              Change password
            </button>
            {message && (
              <p className="hint" role="status">
                {message}
              </p>
            )}
          </form>
        </div>
      </section>
      {accountSectionsOf().map((section) => (
        <Fragment key={section.id}>{section.render(me)}</Fragment>
      ))}
    </>
  )
}
