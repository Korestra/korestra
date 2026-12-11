// SPDX-License-Identifier: Apache-2.0
/**
 * The pages and their addresses.
 * Kept apart from App so a page can move the person elsewhere without a
 * circular import.
 */
import type { ProjectAccess } from './ProjectPicker'
import { aliasOf, hasPage, pageOf, pagesIn } from './registry'

/** A page's id: one of the registered pages (`registry.tsx`). */
export type View = string

/** `/` is Home; every other page is `/<id>`. */
export function pathOf(view: View): string {
  return view === 'home' ? '/' : `/${view}`
}

/** The page the address names (an older address opens the page that took it over). */
export function viewOfPath(pathname: string): View {
  const path = pathname.replace(/\/+$/, '').replace(/^\//, '')
  if (path !== '' && hasPage(path)) return path
  return aliasOf(path)?.view ?? 'home'
}

export function currentView(): View {
  return viewOfPath(window.location.pathname)
}

/** The tab an older address meant on the page that took it over. */
export function aliasTab(): string | null {
  const path = window.location.pathname.replace(/\/+$/, '').replace(/^\//, '')
  return aliasOf(path)?.tab ?? null
}

const listeners = new Set<() => void>()
export function notifyViewChange() {
  listeners.forEach((l) => l())
}
export function subscribeView(listener: () => void): () => void {
  listeners.add(listener)
  // Back and Forward change the page too.
  window.addEventListener('popstate', listener)
  return () => {
    listeners.delete(listener)
    window.removeEventListener('popstate', listener)
  }
}

/** Go to a page: a new history entry, the project kept in the address. */
export function setView(view: View, search: string = window.location.search) {
  const next = `${pathOf(view)}${search}`
  if (`${window.location.pathname}${window.location.search}` !== next) window.history.pushState(null, '', next)
  notifyViewChange()
}

/** Shared mode: the pages a person may open,
 *  from what the server says they may do in the selected project and their
 *  organization role: each registered page's own rule. */
export function sharedViews(access: ProjectAccess | null, orgAdmin: boolean): Set<View> {
  const views = new Set<View>()
  for (const id of pagesIn('shared')) {
    const allowed = pageOf(id)?.allowed
    if (allowed && allowed(access, orgAdmin)) views.add(id)
  }
  return views
}

/** Where a page the person may not open sends them. */
export const SHARED_FALLBACK: View[] = ['home', 'settings', 'projects', 'usage', 'account']
