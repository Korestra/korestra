// SPDX-License-Identifier: Apache-2.0
import { useCallback, useEffect, useState, useSyncExternalStore, type ReactNode } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import {
  apiFetch,
  bootstrapSession,
  fragmentToken,
  getStoredSession,
  onBootstrapNonce,
  signOut,
  subscribeSession,
} from './session'
import { InviteScreen, ResetScreen, SignInScreen, useMe, type Me } from './Account'
import { TheProject, useAccess, useProjects, useSelectedProject } from './ProjectPicker'
import { useInboxCount } from './Home'
import Palette, { usePaletteShortcut } from './Palette'
import { SHARED_FALLBACK, currentView, pathOf, setView, sharedViews, subscribeView, type View } from './nav'
import { PRODUCT } from './product'
import { Slot, menu, pageOf, pagesIn } from './registry'
// The app's own pages; another package registers more before it mounts.
import './pages'

export { sharedViews, setView }

interface Health {
  status: string
  application: string
  tenant_id: string
  /// Which door this browser is standing at. Local mode bootstraps itself
  /// and has no login; shared mode must offer one.
  mode?: 'local' | 'shared'
  note: string
}

async function fetchHealth(): Promise<Health> {
  const res = await fetch('/healthz')
  if (!res.ok) throw new Error(`healthz failed: ${res.status}`)
  return res.json()
}

async function ensureSessionAndHealth(): Promise<Health> {
  // Local mode bootstraps automatically and has no login screen at any point.
  // Shared mode cannot: there is a person to identify, and the only honest
  // thing to do without a session is to offer the provider's sign-in.
  const nonce = pendingNonce()
  let session: string | null = null
  try {
    session = await bootstrapSession()
  } catch (err) {
    throw new SessionError(
      nonce || !getStoredSession()
        ? `session bootstrap failed: ${String(err)}`
        : String(err),
    )
  }
  if (!session) {
    // Which message to show depends on the mode, and the mode comes from the
    // service. If the service cannot be reached at all we say the local
    // thing, because a sign-in button for an organization we cannot confirm
    // exists would be a guess dressed up as an instruction.
    let mode: Health['mode']
    try {
      mode = (await fetchHealth()).mode
    } catch {
      mode = undefined
    }
    if (mode === 'shared') throw new SignInRequired()
    throw new SessionError('the service did not hand this page a session')
  }
  return fetchHealth()
}

function pendingNonce(): boolean {
  return /(?:^|#|&)bootstrap=/.test(window.location.hash)
}

export class SessionError extends Error {}

/// Shared mode, no session. Not an error in the "something broke" sense —
/// it is the normal state of a browser that has not signed in yet, and it
/// gets its own screen rather than the local "launch link expired" message,
/// which would be nonsense here.
export class SignInRequired extends Error {}

/** A page's stroke icon. */
function NavIcon({ d }: { d: string }) {
  return (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth={1.75} strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
      <path d={d} />
    </svg>
  )
}

/** A menu link: a real address (open in a new tab works), handled in place.
 *  What the page is for is its tooltip, not a second line. */
function NavLink({ view, active, count }: { view: View; active: boolean; count?: number }) {
  const page = pageOf(view)
  if (!page) return null
  const { label, hint, icon } = page
  return (
    <a
      href={pathOf(view)}
      className={`nav-item${active ? ' active' : ''}`}
      aria-current={active ? 'page' : undefined}
      title={hint}
      onClick={(e) => {
        if (e.metaKey || e.ctrlKey || e.shiftKey || e.button !== 0) return
        e.preventDefault()
        setView(view)
      }}
    >
      <NavIcon d={icon} />
      <span className="nav-label">{label}</span>
      {count ? (
        <span className="nav-count" title={`${count} waiting for you`}>
          {count}
        </span>
      ) : null}
    </a>
  )
}

interface NavGroup {
  label: string
  views: View[]
}

/** The menu: the project's pages, then the install's or the organization's. */
function NavGroups({ groups, active, counts }: { groups: NavGroup[]; active: View; counts: Partial<Record<View, number>> }) {
  return (
    <div className="sidebar-nav">
      {groups
        .filter((g) => g.views.length > 0)
        .map((g) => (
          <div className="nav-group" key={g.label}>
            <p className={`nav-group-label${g.label === 'Project' ? ' hidden' : ''}`}>{g.label}</p>
            <ul>
              {g.views.map((v) => (
                <li key={v}>
                  <NavLink view={v} active={active === v || (active === 'ask-all' && v === 'ask')} count={counts[v]} />
                </li>
              ))}
            </ul>
          </div>
        ))}
    </div>
  )
}

/** The mark and the name, then where this Korestra lives. */
/** Narrow screens: the menu folds away behind one button, so a page starts
 *  on the first screen. It folds again when a page is chosen. */
function useFoldedMenu(shown: View): [boolean, () => void] {
  const [open, setOpen] = useState(false)
  useEffect(() => setOpen(false), [shown])
  return [open, () => setOpen((o) => !o)]
}

function MenuToggle({ open, onToggle }: { open: boolean; onToggle: () => void }) {
  return (
    <button
      type="button"
      className="btn btn-ghost btn-sm sidebar-menu-toggle"
      aria-expanded={open}
      aria-label={open ? 'Close the menu' : 'Open the menu'}
      onClick={onToggle}
      data-testid="menu-toggle"
    >
      {open ? 'Close' : 'Menu'}
    </button>
  )
}

function Brand({ sub }: { sub: string }) {
  return (
    <div className="brand">
      <div className="brand-mark" aria-hidden="true">
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth={2.2} strokeLinecap="round" strokeLinejoin="round">
          <path d="M12 3 3 8l9 5 9-5zM3 13l9 5 9-5" />
        </svg>
      </div>
      <div className="brand-text">
        <h1 className="brand-title">{PRODUCT}</h1>
        <p className="brand-sub">{sub}</p>
      </div>
    </div>
  )
}

/** Opens the jump list; Ctrl K / ⌘ K does the same from anywhere. */
function SearchButton({ onOpen }: { onOpen: () => void }) {
  const mac = typeof navigator !== 'undefined' && /Mac|iPhone|iPad/.test(navigator.platform)
  return (
    <button type="button" className="sidebar-search" onClick={onOpen} aria-keyshortcuts="Control+K Meta+K">
      <NavIcon d="M11 19a8 8 0 1 0 0-16 8 8 0 0 0 0 16zM21 21l-4.3-4.3" />
      <span className="grow">Jump to</span>
      <span className="kbd">{mac ? '⌘' : 'Ctrl'}</span>
      <span className="kbd">K</span>
    </button>
  )
}

/** The jump list's open state and its shortcut. */
function usePalette(): [boolean, () => void, () => void] {
  const [open, setOpen] = useState(false)
  const show = useCallback(() => setOpen(true), [])
  const hide = useCallback(() => setOpen(false), [])
  usePaletteShortcut(show)
  return [open, show, hide]
}

/** Old addresses (`/review`, `/brief`…) are rewritten to the page that took them over. */
function useCanonicalAddress(view: View) {
  useEffect(() => {
    const path = pathOf(view)
    if (window.location.pathname !== path && view !== 'home' && window.location.pathname !== `${path}/`)
      window.history.replaceState(null, '', `${path}${window.location.search}${window.location.hash}`)
    if (view === 'home' && window.location.pathname !== '/' && !/^\/(overview|brief)?\/?$/.test(window.location.pathname))
      window.history.replaceState(null, '', `/${window.location.search}${window.location.hash}`)
  }, [view])
}

function Main({ view, children }: { view: View; children: ReactNode }) {
  return <main className={`view${view === 'ask' ? ' view--chat' : ''}`}>{children}</main>
}

// The API owns truth; the UI never marks anything approved locally.
export function App() {
  const queryClient = useQueryClient()
  const view = useSyncExternalStore(subscribeView, currentView, () => 'home' as View)
  // A new launch link pasted into an open tab (server restarted) is a
  // same-document navigation: re-run bootstrap instead of showing a stale
  // 401 forever.
  useEffect(
    () =>
      onBootstrapNonce(() => {
        queryClient.invalidateQueries({ queryKey: ['healthz'] })
      }),
    [queryClient],
  )
  const health = useQuery({
    queryKey: ['healthz'],
    queryFn: ensureSessionAndHealth,
  })

  if (health.isPending)
    return (
      <div className="app-shell">
        <main className="container" aria-busy="true">
          <p className="muted">Checking local service…</p>
        </main>
      </div>
    )
  const signedInAgain = () => {
    void queryClient.invalidateQueries()
  }
  if (health.isError) {
    if (health.error instanceof SignInRequired) {
      // Shared mode, nobody signed in: an invitation or a reset link in the
      // address, else the sign-in page.
      const invite = fragmentToken('invite')
      if (invite) return <InviteScreen token={invite} signedIn={false} onDone={signedInAgain} />
      const reset = fragmentToken('reset')
      if (reset) return <ResetScreen token={reset} onDone={signedInAgain} />
      return <SignInScreen onSignedIn={signedInAgain} />
    }
    if (health.error instanceof SessionError)
      return (
        <div className="app-shell">
          <main className="container" role="alert" data-testid="session-error">
            <div className="card">
              <div className="card-body">
                <h1 className="page-title">Session could not be established</h1>
                <p className="muted">
                  The service did not hand this page a session. Open the address printed by{' '}
                  <code>korestra serve</code> (<code>http://127.0.0.1:&lt;port&gt;/</code>) in this
                  browser; if it still fails, restart <code>korestra serve</code>. Nothing was
                  approved or changed.
                </p>
              </div>
            </div>
          </main>
        </div>
      )
    return (
      <div className="app-shell">
        <main className="container" role="alert">
          <div className="card">
            <div className="card-body">
              <h1 className="page-title">Local service unavailable</h1>
              <p className="muted">
                The {PRODUCT} loopback service is not responding. Start it with{' '}
                <code>korestra serve</code>. No data was lost; approved memory lives in the local
                ledger.
              </p>
            </div>
          </div>
        </main>
      </div>
    )
  }

  if (health.data.mode === 'shared') return <SharedShell view={view} />
  return <LocalLayout view={view} status={health.data.status} />
}

/** Local mode: the owner, every page. */
function LocalLayout({ view, status }: { view: View; status: string }) {
  const project = useSelectedProject()
  const inbox = useInboxCount(project, true)
  const [palette, openPalette, closePalette] = usePalette()
  // Pages of the signed-in server have no counterpart here.
  const shown: View = pageOf(view)?.modes.includes('local') ? view : 'home'
  useCanonicalAddress(shown)
  const [menuOpen, toggleMenu] = useFoldedMenu(shown)
  const projectViews = menu('local', 'project')
  const installViews = menu('local', 'install')
  const groups: NavGroup[] = [
    { label: 'Project', views: projectViews },
    { label: 'This computer', views: installViews },
  ]
  const paletteViews = [
    ...projectViews,
    ...pagesIn('local').filter((v) => pageOf(v)?.palette),
    ...installViews,
  ]
  return (
    <div className="app-shell app-shell--sidebar">
      <nav className={`sidebar${menuOpen ? ' sidebar--open' : ''}`} aria-label="Primary">
        <Brand sub="This computer" />
        <MenuToggle open={menuOpen} onToggle={toggleMenu} />
        <Slot name="sidebar.project" fallback={<TheProject />} />
        <SearchButton onOpen={openPalette} />
        <NavGroups groups={groups} active={shown} counts={{ inbox }} />
        <div className="sidebar-footer">
          <ServiceStatus status={status} />
        </div>
      </nav>
      <Main view={shown}>{pageOf(shown)?.render({ mode: 'local', orgAdmin: true })}</Main>
      {palette && <Palette views={paletteViews} onClose={closePalette} />}
    </div>
  )
}

/// Shared mode: a signed-in person in an organization.
function SharedShell({ view }: { view: View }) {
  const queryClient = useQueryClient()
  const me = useMe()
  const invite = fragmentToken('invite')
  // A reset link opened while signed in is used, not dropped: it names the
  // account it is for.
  const reset = fragmentToken('reset')
  useEffect(() => {
    // A sign-in that ended (expired, signed out elsewhere): back to sign-in.
    if (me.isError) void queryClient.invalidateQueries({ queryKey: ['healthz'] })
  }, [me.isError, queryClient])
  if (me.isPending)
    return (
      <div className="app-shell">
        <main className="container" aria-busy="true">
          <p className="muted">Signing in…</p>
        </main>
      </div>
    )
  if (me.isError) return null
  if (invite)
    return (
      <InviteScreen
        token={invite}
        signedIn
        onDone={() => {
          void queryClient.invalidateQueries()
        }}
      />
    )
  if (reset)
    return (
      <ResetScreen
        token={reset}
        onDone={() => {
          void queryClient.invalidateQueries()
        }}
      />
    )
  return <SharedLayout me={me.data} view={view} />
}

const ROLE_WORDS: Record<string, string> = { owner: 'Owner', admin: 'Admin', member: 'Member' }

function SharedLayout({ me, view }: { me: Me; view: View }) {
  const admin = me.account.platform_admin
  const inOrg = me.current_org !== null
  const orgAdmin = me.role === 'owner' || me.role === 'admin'
  const projects = useProjects()
  const access = useAccess()
  const project = useSelectedProject()
  const inbox = useInboxCount(project, !!access?.review)
  const [palette, openPalette, closePalette] = usePalette()
  // A project page waits until the person's role in the selected project is
  // known (the picker replaces a project they are not in), so it never asks
  // for what they may not read.
  const settled =
    !inOrg || (!projects.isLoading && (access !== null || (projects.data?.length ?? 0) === 0))
  const allowed = sharedViews(access, orgAdmin)
  if (admin) allowed.add('organization')
  const projectViews = menu('shared', 'project')
  const orgViews = menu('shared', 'organization')
  const groups: NavGroup[] = inOrg
    ? [
        { label: 'Project', views: projectViews.filter((v) => allowed.has(v)) },
        { label: me.current_org?.name ?? 'Organization', views: orgViews.filter((v) => allowed.has(v)) },
      ]
    : admin
      ? [{ label: 'Server', views: ['organization'] }]
      : []
  // The install's Connectors page is a login of the person askings, on Account.
  const asked: View = view === 'connectors' ? 'account' : view
  const open = (v: View) => {
    const p = pageOf(v)
    return !!p && p.modes.includes('shared') && (!p.allowed || allowed.has(v))
  }
  const fallback = SHARED_FALLBACK.find((v) => allowed.has(v)) ?? 'account'
  const shown: View = !inOrg ? (admin && asked !== 'account' ? 'organization' : 'account') : open(asked) ? asked : fallback
  useCanonicalAddress(shown)
  const [menuOpen, toggleMenu] = useFoldedMenu(shown)
  // What the main area shows: nothing about a project until the role is known.
  const page: View | null = settled || pageOf(shown)?.withoutProject ? shown : null
  const roleLine = me.role ? `${ROLE_WORDS[me.role] ?? me.role} · ${me.current_org?.name ?? ''}` : (me.current_org?.name ?? '')
  const initials = (me.account.display_name ?? me.account.email)
    .split(/[\s@.]+/)
    .filter(Boolean)
    .slice(0, 2)
    .map((w) => w.charAt(0).toUpperCase())
    .join('')
  return (
    <div className="app-shell app-shell--sidebar" data-testid="shared-shell">
      <nav className={`sidebar${menuOpen ? ' sidebar--open' : ''}`} aria-label="Primary">
        <Brand sub={me.current_org?.name ?? 'No organization yet'} />
        <MenuToggle open={menuOpen} onToggle={toggleMenu} />
        {inOrg && <Slot name="sidebar.project" canCreate={orgAdmin} fallback={<TheProject />} />}
        {inOrg && <SearchButton onOpen={openPalette} />}
        <NavGroups groups={groups} active={shown} counts={{ inbox }} />
        <div className="sidebar-footer">
          <Slot
            name="sidebar.organization"
            me={me}
            fallback={
              me.orgs.length === 0 ? (
                <span className="pill warn" data-testid="no-org">
                  no organization
                </span>
              ) : null
            }
          />
          <div className="sidebar-person">
            <span className="avatar" aria-hidden="true">
              {initials}
            </span>
            <span className="sidebar-person-name" data-testid="account-pill" title={me.account.email}>
              <span>{me.account.display_name ?? me.account.email}</span>
              <span className="faint small">{roleLine}</span>
            </span>
          </div>
          <div className="row sidebar-person-actions">
            <NavLink view="account" active={shown === 'account'} />
            <button
              type="button"
              className="btn btn-ghost btn-sm"
              data-testid="sign-out"
              onClick={() => {
                void signOut().then(() => window.location.reload())
              }}
            >
              Sign out
            </button>
          </div>
        </div>
      </nav>
      <Main view={shown}>
        {!inOrg && !admin && shown === 'account' && (
          <p className="notice" style={{ marginBottom: '1rem' }}>
            You are not in an organization yet. Ask its administrator for an invitation link.
          </p>
        )}
        {inOrg && settled && !orgAdmin && (projects.data?.length ?? 0) === 0 && (
          <p className="notice" style={{ marginBottom: '1rem' }} data-testid="no-project-notice">
            You are not in a project yet. A project admin or an organization admin can add you to one.
          </p>
        )}
        {page === null && (
          <p className="muted" data-testid="page-waiting">
            Loading…
          </p>
        )}
        {page !== null && pageOf(page)?.render({ mode: 'shared', me, orgAdmin })}
      </Main>
      {palette && (
        <Palette views={[...projectViews, ...orgViews, 'account'].filter((v) => open(v))} onClose={closePalette} />
      )}
    </div>
  )
}

/** The one line the sidebar needs: is the service answering, and is this
 *  page's session accepted. Details are on This computer → Health. */
function ServiceStatus({ status }: { status: string }) {
  // The session is read reactively: after a re-bootstrap the key changes and
  // the probe refetches with the fresh session instead of keeping a stale 401
  // (a plain getStoredSession() in render is NOT reactive).
  const session = useSyncExternalStore(subscribeSession, getStoredSession, () => null)
  const probe = useQuery({
    queryKey: ['session-probe', session],
    queryFn: async () => {
      const res = await apiFetch('/api/v1/projects')
      return res.status
    },
    retry: false,
  })
  // 401/403: this page's session is not accepted (a restarted server).
  const rejected = probe.data === 401 || probe.data === 403
  const ok = status === 'ok' && !rejected
  return (
    <span
      className={`sidebar-status${ok ? '' : ' warn'}`}
      data-testid="service-pill"
      data-session={probe.data ?? ''}
      title={rejected ? `This page's session was not accepted (${probe.data}); reload the page.` : undefined}
    >
      <span className="dot" />
      {rejected ? 'Session expired — reload' : ok ? `${PRODUCT} is running` : `${PRODUCT}: ${status}`}
    </span>
  )
}
