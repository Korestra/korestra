// SPDX-License-Identifier: Apache-2.0
/**
 * What the app is made of: its pages and where they sit in the menu, the
 * addresses older links still use, the tabs of the settings and organization
 * pages, the sections of Account, named slots inside shared components, and
 * where the projects come from.
 *
 * The app registers its own (`pages.tsx`). Another package that wraps the
 * app registers more before it mounts it (`mount.tsx`): a page, a tab, a
 * section or a slot it registers is shown where the app shows its own.
 */
import { createElement, type ComponentType, type ReactNode } from 'react'
import type { AuthConfig, Me } from './Account'
import type { ProjectAccess, ProjectRow } from './ProjectPicker'
import type { UseQueryResult } from '@tanstack/react-query'

/** The way the server runs: without sign-in, or with it. */
export type Mode = 'local' | 'shared'

/** Where a page sits in the menu: the project's pages, then this computer's
 *  (without sign-in) or the organization's (with it). */
export type MenuGroup = 'project' | 'install' | 'organization'

/** What a page is shown with. */
export interface PageContext {
  mode: Mode
  /** The signed-in person, where people sign in. */
  me?: Me
  /** Whether that person administers the organization. */
  orgAdmin: boolean
}

export interface Page {
  id: string
  label: string
  /** What the page is for: its tooltip in the menu and its line in Ctrl K. */
  hint: string
  /** One stroke icon path (24 × 24). */
  icon: string
  /** The ways to run it is offered in. */
  modes: Mode[]
  /** Its menu group in each way to run; none: reached by address and Ctrl K. */
  menu?: Partial<Record<Mode, MenuGroup>>
  /** Its place in its menu group (lower first). */
  order?: number
  /** Where people sign in: may this person open it, from what they may do
   *  in the selected project and whether they administer the organization.
   *  Absent: everyone. */
  allowed?: (access: ProjectAccess | null, orgAdmin: boolean) => boolean
  /** Shown before the person's role in the selected project is known. */
  withoutProject?: boolean
  /** Offered in Ctrl K although it has no menu place. */
  palette?: boolean
  render: (ctx: PageContext) => ReactNode
}

const pages = new Map<string, Page>()
const defaultPages = new Set<string>()

/** Add a page, or replace one with the same id. `asDefault`: only when no
 *  other package registered that id (the app's own, whatever the order of
 *  imports). */
export function registerPage(page: Page, asDefault = false) {
  if (asDefault && pages.has(page.id) && !defaultPages.has(page.id)) return
  pages.set(page.id, page)
  if (asDefault) defaultPages.add(page.id)
  else defaultPages.delete(page.id)
}

export function pageOf(id: string): Page | undefined {
  return pages.get(id)
}

export function hasPage(id: string): boolean {
  return pages.has(id)
}

/** The pages of `group` in `mode`, in menu order. */
export function menu(mode: Mode, group: MenuGroup): string[] {
  return [...pages.values()]
    .filter((p) => p.modes.includes(mode) && p.menu?.[mode] === group)
    .sort((a, b) => (a.order ?? 0) - (b.order ?? 0))
    .map((p) => p.id)
}

/** Every page offered in `mode`. */
export function pagesIn(mode: Mode): string[] {
  return [...pages.values()].filter((p) => p.modes.includes(mode)).map((p) => p.id)
}

/** An address older links, bookmarks and notifications still use: the page
 *  that took it over, and the tab on it they meant. */
interface Alias {
  view: string
  tab?: string
}

const aliases = new Map<string, Alias>()

export function registerAlias(path: string, view: string, tab?: string) {
  aliases.set(path, { view, tab })
}

export function aliasOf(path: string): Alias | undefined {
  return aliases.get(path)
}

/** A tab of a project's settings. */
export interface SettingsTab {
  id: string
  label: string
  /** Its place among the tabs (lower first). */
  order: number
  /** On the top row, or under Advanced. */
  under?: 'top' | 'advanced'
  /** Whether it is shown, from the way the server runs and what the person
   *  may do in the project. */
  shown: (shared: boolean, access: ProjectAccess) => boolean
  render: (project: string, shared: boolean) => ReactNode
}

const settingsTabs = new Map<string, SettingsTab>()

export function registerSettingsTab(tab: SettingsTab) {
  settingsTabs.set(`${tab.under ?? 'top'}:${tab.id}`, tab)
}

export function settingsTabsOf(under: 'top' | 'advanced'): SettingsTab[] {
  return [...settingsTabs.values()]
    .filter((t) => (t.under ?? 'top') === under)
    .sort((a, b) => a.order - b.order)
}

/** A tab of the organization page. */
export interface OrgTab {
  id: string
  label: string
  /** The page's line under its title when the person is in no organization. */
  sub?: string
  order: number
  /** Whether this person sees it; `inOrg`: whether they are in one. */
  shown: (me: Me) => boolean
  render: (me: Me) => ReactNode
}

const orgTabs = new Map<string, OrgTab>()

export function registerOrgTab(tab: OrgTab) {
  orgTabs.set(tab.id, tab)
}

export function orgTabsOf(me: Me): OrgTab[] {
  return [...orgTabs.values()].filter((t) => t.shown(me)).sort((a, b) => a.order - b.order)
}

/** A section of Account, after the password. */
export interface AccountSection {
  id: string
  order: number
  render: (me: Me) => ReactNode
}

const accountSections = new Map<string, AccountSection>()

export function registerAccountSection(section: AccountSection) {
  accountSections.set(section.id, section)
}

export function accountSectionsOf(): AccountSection[] {
  return [...accountSections.values()].sort((a, b) => a.order - b.order)
}

/** Named places inside the app's components where another package shows
 *  something of its own. Nothing is shown in a slot nobody filled. */
// eslint-disable-next-line @typescript-eslint/no-explicit-any
const slots = new Map<string, ComponentType<any>>()

// eslint-disable-next-line @typescript-eslint/no-explicit-any
export function registerSlot(name: string, component: ComponentType<any>) {
  slots.set(name, component)
}

export function hasSlot(name: string): boolean {
  return slots.has(name)
}

/** What fills the slot `name`, given `props`; `fallback` (or nothing) when
 *  nobody did. */
export function Slot({
  name,
  fallback = null,
  ...props
}: { name: string; fallback?: ReactNode } & Record<string, unknown>) {
  const filling = slots.get(name)
  return filling ? createElement(filling, props) : fallback
}

/** Where the projects come from: the hooks every page uses to find the
 *  project it is about. */
export interface ProjectSource {
  /** The projects the person can open. */
  useProjects: () => UseQueryResult<ProjectRow[]>
  /** The project every page shows, or none. */
  useSelectedProject: () => string | null
  /** The same, outside a component (in a callback, a cache key). */
  current: () => string | null
}

let projectSource: ProjectSource | null = null
let projectSourceIsDefault = false

/** Name where the projects come from. `asDefault`: only when no other
 *  package named one (the app's own, whatever the order of imports). */
export function registerProjectSource(source: ProjectSource, asDefault = false) {
  if (asDefault && projectSource && !projectSourceIsDefault) return
  projectSource = source
  projectSourceIsDefault = asDefault
}

export function currentProjectSource(): ProjectSource {
  if (!projectSource) throw new Error('no project source is registered')
  return projectSource
}

/** The currently selected project id if a project source is registered, else null. */
export function maybeProjectId(): string | null {
  return projectSource?.current() ?? null
}

/** A way to sign in beside a password, on the sign-in page. */
export interface SignInMethodView {
  id: string
  /** The button that switches to it. */
  button: string
  /** Whether the server offers it (`/api/v1/auth/config`). */
  offered: (config: AuthConfig | undefined) => boolean
  /** Its form. */
  render: () => ReactNode
  /** What the page says when the browser came back from it with a problem. */
  arrivedWith?: () => string | null
}

const signInMethods = new Map<string, SignInMethodView>()

export function registerSignInMethod(method: SignInMethodView) {
  signInMethods.set(method.id, method)
}

export function signInMethodsOf(): SignInMethodView[] {
  return [...signInMethods.values()]
}

/** Words another package may put its own way. */
const texts = new Map<string, string>()

export function registerText(key: string, words: string) {
  texts.set(key, words)
}

/** The words registered for `key`, else `fallback`. */
export function text(key: string, fallback: string): string {
  return texts.get(key) ?? fallback
}

/** Whether a value of a choice setting is offered, with sign-in or without. */
export type ChoiceFilter = (setting: string, option: string, local: boolean) => boolean

const choiceFilters: ChoiceFilter[] = []

/** Another package may withhold a value of a choice setting it added. */
export function registerChoiceFilter(filter: ChoiceFilter) {
  choiceFilters.push(filter)
}

/** Whether `option` of `setting` is offered here. */
export function choiceOffered(setting: string, option: string, local: boolean): boolean {
  return choiceFilters.every((f) => f(setting, option, local))
}

/** Rows of settings another package adds to a section of a project's settings. */
export interface SettingRows {
  title: string
  names: string[]
}

const settingRows = new Map<string, SettingRows[]>()

/** Show the settings `names` under `title` in `section`: `model` (under a
 *  heading), `model.head` (above the choice of source, no heading shown). */
export function registerSettingRows(section: string, rows: SettingRows) {
  settingRows.set(section, [...(settingRows.get(section) ?? []), rows])
}

export function settingRowsOf(section: string): SettingRows[] {
  return settingRows.get(section) ?? []
}

/** Tabs of a place in the app (`agent`, …) another package adds. */
export interface TabEntry<C> {
  id: string
  label: string
  /** Its place among the tabs (lower first); the app's own come first. */
  order: number
  shown: (ctx: C) => boolean
  render: (ctx: C) => ReactNode
}

// eslint-disable-next-line @typescript-eslint/no-explicit-any
const tabs = new Map<string, Map<string, TabEntry<any>>>()

export function registerTab<C>(place: string, tab: TabEntry<C>) {
  if (!tabs.has(place)) tabs.set(place, new Map())
  tabs.get(place)!.set(tab.id, tab)
}

export function tabsOf<C>(place: string, ctx: C): TabEntry<C>[] {
  return [...(tabs.get(place)?.values() ?? [])].filter((t) => t.shown(ctx)).sort((a, b) => a.order - b.order)
}

/** Sentences, or parts of one, that depend on what they are about and that
 *  another package may put its own way. */
// eslint-disable-next-line @typescript-eslint/no-explicit-any
const phrases = new Map<string, (arg: any) => string>()

export function registerPhrase<A>(key: string, words: (arg: A) => string) {
  phrases.set(key, words)
}

/** The registered words for `key` about `arg`, else `fallback`'s. */
export function phrase<A>(key: string, arg: A, fallback: (arg: A) => string): string {
  return (phrases.get(key) ?? fallback)(arg)
}
