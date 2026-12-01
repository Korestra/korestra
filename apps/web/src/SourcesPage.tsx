// SPDX-License-Identifier: Apache-2.0
import { useState } from 'react'
import { useSelectedProject } from './ProjectPicker'
import { ProjectPart } from './Projects'
import { SearchModeCard } from './Agent'
import { DiscoveryCard } from './Discovery'
import AgentSources from './AgentSources'
import { UploadsPanel } from './Uploads'
import Excludes from './Excludes'
import Coverage from './Coverage'
import { Tabs } from './ui'
import { aliasTab } from './nav'
import { PRODUCT } from './product'
import { text } from './registry'

type SourcesTab = 'links' | 'found' | 'uploads' | 'excluded' | 'reach'

/**
 * Everything about what Korestra reads for the project:
 * where it looks, the links given,
 * what the agent found and watches, uploads, places never read, and how far
 * the reading reached.
 */
export default function SourcesPage() {
  const project = useSelectedProject()
  const [tab, setTab] = useState<SourcesTab>(() => (aliasTab() === 'found' ? 'found' : 'links'))
  return (
    <>
      <div className="page-head">
        <div>
          <h2 className="page-title">Sources</h2>
          <p className="page-sub">What {PRODUCT} reads for this project, what it found, and what it must never read.</p>
        </div>
      </div>
      {!project ? (
        <p className="empty">{text('no-project', 'Set the project up first.')}</p>
      ) : (
        <div className="stack" key={project}>
          <SearchModeCard projectId={project} />
          <div>
            <Tabs<SourcesTab>
              label="Sources"
              current={tab}
              onChange={setTab}
              tabs={[
                { id: 'links', label: 'Your links' },
                { id: 'found', label: 'Found and watched' },
                { id: 'uploads', label: 'Uploads' },
                { id: 'excluded', label: 'Never read' },
                { id: 'reach', label: 'Reach' },
              ]}
            />
            {tab === 'links' && <ProjectPart part="links" />}
            {tab === 'found' && (
              <div className="stack">
                <DiscoveryCard projectId={project} />
                <div className="embedded">
                  <AgentSources />
                </div>
              </div>
            )}
            {tab === 'uploads' && (
              <section className="card" aria-label="Uploads">
                <div className="card-header">
                  <div>
                    <h3 className="card-title">Uploads</h3>
                    <p className="card-sub">Documents, recordings and meeting transcripts</p>
                  </div>
                </div>
                <div className="card-body">
                  <UploadsPanel projectId={project} />
                </div>
              </section>
            )}
            {tab === 'excluded' && <Excludes project={project} />}
            {tab === 'reach' && <Coverage projectId={project} />}
          </div>
        </div>
      )}
    </>
  )
}
