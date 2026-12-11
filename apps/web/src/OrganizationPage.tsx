// SPDX-License-Identifier: Apache-2.0
import { useState } from 'react'
import type { Me } from './Account'
import { Tabs } from './ui'
import { aliasTab } from './nav'
import { orgTabsOf } from './registry'

/**
 * Where people sign in: the organization's people, invitations and model,
 * and the tabs another package registers.
 */
export default function OrganizationPage({ me }: { me: Me }) {
  const inOrg = me.current_org !== null
  const tabs = orgTabsOf(me)
  const [chosen, setTab] = useState<string | null>(() => aliasTab())
  const tab = tabs.find((t) => t.id === chosen) ?? tabs[0]
  return (
    <>
      <div className="page-head">
        <div>
          <h2 className="page-title">{inOrg ? (me.current_org?.name ?? 'Organization') : (tab?.label ?? 'Organization')}</h2>
          <p className="page-sub">
            {inOrg ? 'People, their roles, invitations and the model projects may borrow.' : (tab?.sub ?? '')}
          </p>
        </div>
      </div>
      {tabs.length > 1 && tab && (
        <Tabs<string>
          label="Organization"
          current={tab.id}
          onChange={setTab}
          tabs={tabs.map((t) => ({ id: t.id, label: t.label }))}
        />
      )}
      <div className="embedded">{tab?.render(me)}</div>
    </>
  )
}
