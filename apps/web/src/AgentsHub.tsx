// SPDX-License-Identifier: Apache-2.0
import { useState } from 'react'
import { FULL_ACCESS, useAccess, useSelectedProject } from './ProjectPicker'
import { AgentCard, FeedbackCard, InstructionsCard, LearnedCard, NextRunFilesCard } from './Agent'
import { ScheduleCard } from './Schedule'
import Agents from './Agents'
import { Tabs } from './ui'
import { text } from './registry'

type AgentsTab = 'project' | 'custom'

/**
 * Every agent of the project on one page:
 * the project agent — run, schedule, instructions, what it asks
 * and learned — for the people who manage the project, and the project's own
 * agents for everyone with a role.
 */
export default function AgentsHub() {
  const project = useSelectedProject()
  const access = useAccess() ?? FULL_ACCESS
  const [chosen, setTab] = useState<AgentsTab>('project')
  const tab: AgentsTab = access.manage ? chosen : 'custom'
  return (
    <>
      <div className="page-head">
        <div>
          <h2 className="page-title">Agents</h2>
          <p className="page-sub">
            {access.manage
              ? 'The project agent keeps memory current. Your own agents each do one focused job.'
              : 'Agents of this project, each doing one focused job with its knowledge.'}
          </p>
        </div>
      </div>
      {!project ? (
        <p className="empty">{text('no-project', 'Set the project up first.')}</p>
      ) : (
        <div key={project}>
          {access.manage && (
            <Tabs<AgentsTab>
              label="Agents"
              current={tab}
              onChange={setTab}
              tabs={[
                { id: 'project', label: 'Project agent' },
                { id: 'custom', label: 'Your agents' },
              ]}
            />
          )}
          {tab === 'project' && (
            <div className="agents-hub">
              <div className="agents-hub-col">
                <AgentCard projectId={project} />
                <ScheduleCard projectId={project} />
                <InstructionsCard projectId={project} />
                <NextRunFilesCard projectId={project} />
              </div>
              <div className="agents-hub-col">
                <FeedbackCard projectId={project} />
                <LearnedCard projectId={project} />
              </div>
            </div>
          )}
          {tab === 'custom' && (
            <div className="embedded">
              <Agents />
            </div>
          )}
        </div>
      )}
    </>
  )
}
