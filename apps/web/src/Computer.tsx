// SPDX-License-Identifier: Apache-2.0
import { useState } from 'react'
import Tools from './Tools'
import McpServers from './McpServers'
import { DependencyPanel } from './Health'
import { CollectionHealthPanel } from './CollectionHealth'
import MaintenancePanel from './Maintenance'
import { Tabs } from './ui'
import { aliasTab } from './nav'
import { PRODUCT } from './product'

type ComputerTab = 'health' | 'tools' | 'mcp' | 'backups'

/**
 * Local mode: what belongs to this install rather than to a project
 *  — whether Korestra and its sources
 * work, the tools models may use, the MCP servers you connected, backups and
 * starting with the computer.
 */
export default function Computer() {
  const [tab, setTab] = useState<ComputerTab>(() => {
    const t = aliasTab()
    return t === 'tools' ? 'tools' : t === 'backups' ? 'backups' : 'health'
  })
  return (
    <>
      <div className="page-head">
        <div>
          <h2 className="page-title">This computer</h2>
          <p className="page-sub">Whether {PRODUCT} works here, what its models may use, and keeping it safe.</p>
        </div>
      </div>
      <Tabs<ComputerTab>
        label="This computer"
        current={tab}
        onChange={setTab}
        tabs={[
          { id: 'health', label: 'Health' },
          { id: 'tools', label: 'Tools' },
          { id: 'mcp', label: 'MCP servers' },
          { id: 'backups', label: 'Backups and startup' },
        ]}
      />
      {tab === 'health' && (
        <div className="stack">
          <DependencyPanel />
          <CollectionHealthPanel />
        </div>
      )}
      <div className="embedded">
        {tab === 'tools' && <Tools />}
        {tab === 'mcp' && <McpServers />}
        {tab === 'backups' && <MaintenancePanel />}
      </div>
    </>
  )
}
