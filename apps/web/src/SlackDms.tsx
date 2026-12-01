// SPDX-License-Identifier: Apache-2.0
/** Reading Slack direct messages and group DMs beside the linked channels. */
import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { apiFetch } from './session'
import { phrase, Slot, text } from './registry'

/** What the server says about reading Slack DMs (`GET …/slack-dms`); another
 *  package may add fields, which its slots and words read. */
export interface SlackDmsState {
  slack_sources: number
  include: boolean
  reads_as_you: boolean
  /** Shared mode: the project's Slack account is its project admin's own. */
  shared?: boolean
  [more: string]: unknown
}

/** The owner's Slack DMs and group DMs, beside the linked channels — read as
 *  the owner, never a bot; in shared mode the project admin's, with the
 *  project's Slack account. Shown only for a project with a Slack source. */
export default function SlackDms({ projectId, disabled }: { projectId: string; disabled: boolean }) {
  const queryClient = useQueryClient()
  const key = ['project', projectId, 'slack-dms']
  const query = useQuery({
    queryKey: key,
    queryFn: async (): Promise<SlackDmsState | null> => {
      const res = await apiFetch(`/api/v1/projects/${projectId}/slack-dms`)
      if (!res.ok) return null
      return (await res.json()) as SlackDmsState
    },
  })
  const [error, setError] = useState<string | null>(null)
  const save = useMutation({
    mutationFn: async (include: boolean) => {
      const res = await apiFetch(`/api/v1/projects/${projectId}/slack-dms`, {
        method: 'PUT',
        body: JSON.stringify({ include }),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.error ?? `not saved (${res.status})`)
      return data as SlackDmsState
    },
    onSuccess: (data) => {
      setError(null)
      queryClient.setQueryData(key, data)
    },
    onError: (e: Error) => setError(e.message),
  })
  const state = query.data
  if (!state || state.slack_sources === 0) return null
  // Shared mode with nothing to read as: what it needs (empty: say nothing).
  const noLogin =
    state.shared && !state.reads_as_you
      ? phrase(
          'slack-dms.no-login',
          state,
          () =>
            "The scheduled agent has no Slack login to read with. This needs the project admin's own Slack (Settings → Connectors: a user token xoxp-…).",
        )
      : ''
  return (
    <>
      <label className="radio-row">
        <input
          type="checkbox"
          data-testid="slack-dms"
          checked={state.include}
          disabled={disabled || save.isPending}
          onChange={(e) => save.mutate(e.target.checked)}
        />
        <span>
          <strong>
            {phrase('slack-dms.title', state, (s) =>
              s.shared ? "Also read the project admin's Slack DMs and group DMs" : 'Also read my Slack DMs and group DMs',
            )}
          </strong>
          <br />
          <span className="muted small">
            {phrase('slack-dms.how', state, (s) =>
              s.shared
                ? "Read by the scheduled project agent only, with the project's Slack account (Settings → Connectors), beside the linked channels, and sent to the model like any source; only what is about the project is kept, and personal talk is left out. Other people in those conversations are not asked."
                : 'Read as you by the project agent only, beside the linked channels, and sent to the model like any source; only what is about the project is kept, and personal talk is left out. Other people in those conversations are not asked.',
            )}
          </span>
        </span>
      </label>
      <Slot name="slack-dms.after" state={state} />
      {noLogin && (
        <p className="muted small" role="status">
          {noLogin}
        </p>
      )}
      {!state.shared && state.include && !state.reads_as_you && (
        <p className="muted small" role="status">
          {`This needs your own Slack sign-in: Connectors → Slack (${text('slack-dms.sign-in-ways', 'Sign in with Slack or an xoxp-… token')}).`}
        </p>
      )}
      {error && (
        <p className="error small" role="alert">
          {error}
        </p>
      )}
    </>
  )
}
