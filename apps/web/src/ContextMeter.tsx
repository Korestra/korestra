// SPDX-License-Identifier: Apache-2.0
import { contextLabel } from './models'

/** 210000 → "210K", 1000000 → "1M". */
const short = (n: number) => contextLabel(n).replace(' tokens', '') || '0'

// How full a model's context is:
// a chat or a custom agent's run (from its last model call, live while a
// reply streams) and the project agent's run (at its last step), so a person
// knows how much room is left and whether to compact.

/** What a model call sent of what the model can read (its window less room
 *  for the answer), and the share at which it is compacted. */
export interface ContextUse {
  used_tokens: number
  window_tokens: number
  percent: number
  compact_at: number
}

/** Points before the compaction mark at which a chat is advised to compact. */
const NEAR = 15

export function ContextMeter({
  use,
  kind,
  peak,
  compacted = false,
}: {
  use: ContextUse | null | undefined
  kind: 'chat' | 'agent'
  /** The project agent's largest share in the run. */
  peak?: number
  /** A chat compacted since its last reply: the next message starts small. */
  compacted?: boolean
}) {
  if (compacted)
    return (
      <span className="context-meter ok" data-testid="context-meter" data-level="ok">
        Context compacted — the next message starts small
      </span>
    )
  if (!use) return null
  const level = use.percent >= use.compact_at ? 'full' : use.percent >= use.compact_at - NEAR ? 'high' : 'ok'
  const title =
    `About ${short(use.used_tokens)} of the ${short(use.window_tokens)} tokens the model can read are used. ` +
    (kind === 'chat'
      ? `Earlier messages are compacted on their own at ${use.compact_at}%; type /compact to keep a summary now and start the next message small.`
      : `The agent compacts its context at ${use.compact_at}%.`)
  return (
    <span
      className={`context-meter ${level}`}
      data-testid="context-meter"
      data-level={level}
      role="meter"
      aria-label="Context used"
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={use.percent}
      title={title}
    >
      <span className="context-bar" aria-hidden="true">
        <span className="context-fill" style={{ width: `${Math.min(use.percent, 100)}%` }} />
      </span>
      <span>
        Context {use.percent}%{peak !== undefined && peak > use.percent ? ` · peak ${peak}%` : ''}
        {kind === 'agent' ? ` · compacts at ${use.compact_at}%` : ''}
      </span>
      {kind === 'chat' && level !== 'ok' && <span className="context-advice">— type /compact to make room</span>}
    </span>
  )
}
