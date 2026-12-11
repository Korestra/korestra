// SPDX-License-Identifier: Apache-2.0
/**
 * The app's own pages, settings tabs, organization tabs and the project it
 * shows: one project, used by one person without sign-in or by a team.
 * Imported by `App`; another package may replace or add to any of it.
 */
import AskPanel from './Ask'
import Review from './Review'
import Home from './Home'
import SourcesPage from './SourcesPage'
import AgentsHub from './AgentsHub'
import Activity from './Activity'
import ProjectSettingsView from './ProjectSettings'
import { ProjectsView } from './Projects'
import Connectors from './Connectors'
import Usage from './Usage'
import Computer from './Computer'
import OrganizationPage from './OrganizationPage'
import { AccountView } from './Account'
import Clip from './Clip'
import { registerAlias, registerOrgTab, registerPage } from './registry'
import './one-project'
import OrgAdmin from './OrgAdmin'
import SignInApps from './SignInApps'
import { PRODUCT } from './product'


const read = (a: { read: boolean } | null) => !!a?.read

registerPage(
  {
    id: 'home',
    label: 'Home',
    hint: 'What needs you and what changed',
    icon: 'M3 10.5 12 3l9 7.5V20a1 1 0 0 1-1 1h-5v-6h-6v6H4a1 1 0 0 1-1-1z',
    modes: ['local', 'shared'],
    menu: { local: 'project', shared: 'project' },
    order: 10,
    allowed: read,
    render: (ctx) => (ctx.mode === 'shared' ? <Home canCreate={ctx.orgAdmin} /> : <Home />),
  },
  true,
)
registerPage(
  {
    id: 'ask',
    label: 'Ask',
    hint: 'Chat with cited answers',
    icon: 'M21 12a8 8 0 0 1-11.6 7.1L4 20l1-4.6A8 8 0 1 1 21 12z',
    modes: ['local', 'shared'],
    menu: { local: 'project', shared: 'project' },
    order: 20,
    allowed: read,
    render: (ctx) => (ctx.mode === 'shared' ? <AskPanel team /> : <AskPanel withScope />),
  },
  true,
)
registerPage(
  {
    id: 'inbox',
    label: 'Inbox',
    hint: 'Conflicts and new memory to decide',
    icon: 'M22 12h-6l-2 3h-4l-2-3H2M5.5 5h13L22 12v6a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2v-6z',
    modes: ['local', 'shared'],
    menu: { local: 'project', shared: 'project' },
    order: 30,
    allowed: (a) => !!a?.review,
    render: () => <Review view="inbox" />,
  },
  true,
)
registerPage(
  {
    id: 'memory',
    label: 'Memory',
    hint: 'What the project knows, and on what evidence',
    icon: 'M4 5a2 2 0 0 1 2-2h14v15H6a2 2 0 0 0-2 2zM4 20a2 2 0 0 0 2 2h14v-4M8 7h8M8 11h6',
    modes: ['local', 'shared'],
    menu: { local: 'project', shared: 'project' },
    order: 40,
    allowed: read,
    render: () => <Review view="memory" />,
  },
  true,
)
registerPage(
  {
    id: 'sources',
    label: 'Sources',
    hint: `What ${PRODUCT} reads, finds and never reads`,
    icon: 'M12 2 2 7l10 5 10-5zM2 12l10 5 10-5M2 17l10 5 10-5',
    modes: ['local', 'shared'],
    menu: { local: 'project', shared: 'project' },
    order: 50,
    allowed: (a) => !!a?.manage,
    render: () => <SourcesPage />,
  },
  true,
)
registerPage(
  {
    id: 'agents',
    label: 'Agents',
    hint: 'The project agent and your own agents',
    icon: 'M12 8V4M8 4h8M5 8h14a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-8a2 2 0 0 1 2-2zM9 13v2M15 13v2',
    modes: ['local', 'shared'],
    menu: { local: 'project', shared: 'project' },
    order: 60,
    allowed: read,
    render: () => <AgentsHub />,
  },
  true,
)
registerPage(
  {
    id: 'activity',
    label: 'Activity',
    hint: 'What ran, what failed and why',
    icon: 'M22 12h-4l-3 9L9 3l-3 9H2',
    modes: ['local', 'shared'],
    menu: { local: 'project', shared: 'project' },
    order: 70,
    allowed: (a) => !!a?.manage,
    render: () => <Activity />,
  },
  true,
)
registerPage(
  {
    id: 'settings',
    label: 'Settings',
    hint: 'Model, connectors, members and more',
    icon: 'M4 21v-7M4 10V3M12 21v-9M12 8V3M20 21v-5M20 12V3M1 14h6M9 8h6M17 16h6',
    modes: ['local', 'shared'],
    menu: { local: 'project', shared: 'project' },
    order: 80,
    // A member reads the settings meant for them; an organization admin
    // grants roles there.
    allowed: (a, orgAdmin) => !!a?.read || !!a?.manage || (orgAdmin && !!a?.members),
    render: (ctx) => <ProjectSettingsView shared={ctx.mode === 'shared'} />,
  },
  true,
)
registerPage(
  {
    id: 'projects',
    label: 'Project',
    hint: 'The project: its name, its links, and setting it up',
    icon: 'M3 3h7v7H3zM14 3h7v7h-7zM14 14h7v7h-7zM3 14h7v7H3z',
    modes: ['local', 'shared'],
    menu: { local: 'install', shared: 'organization' },
    order: 10,
    allowed: () => true,
    withoutProject: true,
    render: (ctx) => <ProjectsView canCreate={ctx.mode === 'local' || ctx.orgAdmin} />,
  },
  true,
)
registerPage(
  {
    id: 'connectors',
    label: 'Connectors',
    hint: 'Connect GitHub, Atlassian, Slack and Google',
    icon: 'M9 2v6M15 2v6M6 8h12v4a6 6 0 0 1-12 0zM12 18v4',
    modes: ['local'],
    menu: { local: 'install' },
    order: 20,
    render: () => <Connectors />,
  },
  true,
)
registerPage(
  {
    id: 'organization',
    label: 'Organization',
    hint: 'People, roles, invitations and model',
    icon: 'M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2M9 11a4 4 0 1 0 0-8 4 4 0 0 0 0 8zM22 21v-2a4 4 0 0 0-3-3.9M16 3.1a4 4 0 0 1 0 7.8',
    modes: ['shared'],
    menu: { shared: 'organization' },
    order: 20,
    allowed: (_a, orgAdmin) => orgAdmin,
    withoutProject: true,
    render: (ctx) => (ctx.me ? <OrganizationPage me={ctx.me} /> : null),
  },
  true,
)
registerPage(
  {
    id: 'usage',
    label: 'Usage',
    hint: 'Tokens and cost of runs and chats',
    icon: 'M3 3v18h18M8 17v-5M13 17V8M18 17v-9',
    modes: ['local', 'shared'],
    menu: { local: 'install', shared: 'organization' },
    order: 30,
    allowed: () => true,
    withoutProject: true,
    render: () => <Usage />,
  },
  true,
)
registerPage(
  {
    id: 'computer',
    label: 'This computer',
    hint: 'Tools, MCP servers, health and backups',
    icon: 'M3 4h18v12H3zM8 20h8M12 16v4',
    modes: ['local'],
    menu: { local: 'install' },
    order: 40,
    render: () => <Computer />,
  },
  true,
)
registerPage(
  {
    id: 'account',
    label: 'Account',
    hint: 'Your password and your sign-in',
    icon: 'M20 21a8 8 0 0 0-16 0M12 13a5 5 0 1 0 0-10 5 5 0 0 0 0 10z',
    modes: ['shared'],
    allowed: () => true,
    withoutProject: true,
    render: (ctx) => (ctx.me ? <AccountView me={ctx.me} /> : null),
  },
  true,
)
registerPage(
  {
    id: 'clip',
    label: 'Clip a page',
    hint: 'Keep a web page in the project',
    icon: 'M10 13a5 5 0 0 0 7.5.5l3-3a5 5 0 0 0-7-7l-1.7 1.7M14 11a5 5 0 0 0-7.5-.5l-3 3a5 5 0 0 0 7 7l1.7-1.7',
    modes: ['local', 'shared'],
    withoutProject: true,
    render: () => <Clip />,
  },
  true,
)

/** Addresses that older links, bookmarks and notifications still use. */
for (const [path, view, tab] of [
  ['', 'home'],
  ['overview', 'home'],
  ['brief', 'home'],
  ['review', 'inbox'],
  ['project-settings', 'settings'],
  ['agent-sources', 'sources', 'found'],
  ['connections', 'connectors'],
  ['tools', 'computer', 'tools'],
  ['maintenance', 'computer', 'backups'],
] as Array<[string, string, string?]>)
  registerAlias(path, view, tab)

registerOrgTab({
  id: 'people',
  label: 'People and model',
  order: 10,
  shown: (me) => me.current_org !== null,
  render: (me) => <OrgAdmin me={me} />,
})
registerOrgTab({
  id: 'sign-in-apps',
  label: 'Sign-in apps',
  sub: 'The OAuth apps behind the connectors’ Sign in buttons.',
  order: 80,
  shown: (me) => me.account.platform_admin,
  render: () => <SignInApps />,
})
