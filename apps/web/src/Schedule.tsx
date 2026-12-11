// SPDX-License-Identifier: Apache-2.0
import { useEffect, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { apiFetch } from './session'
import { PRODUCT } from './product'

interface ScheduleView {
  mode: 'interval' | 'daily' | 'off'
  every_minutes: number
  at_minute_utc: number
  timezone: string
  next_run_at: string | null
  rag_locked?: boolean
  rag_lock_reason?: string | null
}

/** Minutes past midnight UTC, as HH:MM at `offset` minutes east of UTC. */
export function localTime(minuteUtc: number, offset: number): string {
  const m = (((minuteUtc + offset) % 1440) + 1440) % 1440
  return `${String(Math.floor(m / 60)).padStart(2, '0')}:${String(m % 60).padStart(2, '0')}`
}

/** This browser's offset east of UTC, in minutes (India: 330).
 *  UTC is 0, never -0: `Date#getTimezoneOffset` is 0 there, negating it
 *  yields -0, and JSON turns that into 0, so a test in UTC would not match. */
export function browserOffset(): number {
  const minutes = -new Date().getTimezoneOffset()
  return Object.is(minutes, -0) ? 0 : minutes
}

function browserZone(): string {
  try {
    return Intl.DateTimeFormat().resolvedOptions().timeZone || ''
  } catch {
    return ''
  }
}

/**
 * When the project collects: once a day at a set time — a run missed while the
 * machine was off happens as soon as it is on — or every N minutes.
 */
export function ScheduleCard({ projectId, disabled = false }: { projectId: string; disabled?: boolean }) {
  const queryClient = useQueryClient()
  const query = useQuery({
    queryKey: ['schedule', projectId],
    queryFn: async (): Promise<ScheduleView> => {
      const res = await apiFetch(`/api/v1/projects/${projectId}/schedule`)
      if (!res.ok) throw new Error(`schedule unavailable (${res.status})`)
      const data = (await res.json()) as ScheduleView | null
      if (!data || (data.mode !== 'interval' && data.mode !== 'daily' && data.mode !== 'off')) {
        throw new Error('schedule payload was not recognized')
      }
      return data
    },
  })
  const [mode, setMode] = useState<'interval' | 'daily' | 'off'>('interval')
  const [every, setEvery] = useState('60')
  const [at, setAt] = useState('09:00')
  const [error, setError] = useState<string | null>(null)

  useEffect(() => {
    const v = query.data
    if (!v) return
    setMode(v.mode)
    setEvery(String(v.every_minutes))
    if (v.mode === 'daily') setAt(localTime(v.at_minute_utc, browserOffset()))
  }, [query.data])

  const save = useMutation({
    mutationFn: async () => {
      setError(null)
      const body =
        mode === 'off'
          ? { mode }
          : mode === 'daily'
          ? { mode, at, utc_offset_minutes: browserOffset(), timezone: browserZone() || undefined }
          : { mode, every_minutes: Number(every) }
      const res = await apiFetch(`/api/v1/projects/${projectId}/schedule`, {
        method: 'PUT',
        body: JSON.stringify(body),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.detail || data.error || `Error ${res.status}`)
      return data as ScheduleView
    },
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ['schedule', projectId] })
      queryClient.invalidateQueries({ queryKey: ['collection-health'] })
    },
    onError: (e: Error) => setError(e.message),
  })

  const v = query.data
  const summary = !v
    ? ''
    : v.mode === 'off'
      ? 'Scheduled runs are off. Use Run agent now to run it yourself.'
      : v.mode === 'daily'
      ? `Collects once a day at ${localTime(v.at_minute_utc, browserOffset())} (your time; set in ${v.timezone}). A run missed while this machine was off happens as soon as it is on.`
      : `Collects every ${v.every_minutes} minutes.`
  const next = v?.next_run_at ? new Date(v.next_run_at) : null

  return (
    <section className="card" aria-label="Collection schedule">
      <div className="card-header">
        <div>
          <h3 className="card-title">Collection schedule</h3>
          <p className="card-sub">
            When {PRODUCT} reads this project's sources. Each run then reads what changed, sets aside
            what is not about the project, and tells you about conflicts.
          </p>
        </div>
      </div>
      <div className="card-body">
        {query.isLoading && <p className="muted small">Loading…</p>}
        {query.isError && <p className="muted small">The schedule is not available here.</p>}
        {v?.rag_locked && (
          <p className="callout warn" role="status" data-testid="schedule-rag-locked">
            <span>
              <strong>Scheduled runs are locked:</strong>{' '}
              {v.rag_lock_reason ?? 'RAG conversion is in progress for this project.'}
            </span>
          </p>
        )}
        {v && (
          <p className="small" data-testid="schedule-summary">
            {summary}
            {next && (
              <span className="faint">
                {' '}
                Next: {next <= new Date() ? 'now (due)' : next.toLocaleString()}.
              </span>
            )}
          </p>
        )}
        {error && (
          <div role="alert" className="alert" data-testid="schedule-error">
            {error}
          </div>
        )}
        {v && !disabled && (
          <form
            className="row"
            style={{ gap: '0.75rem', flexWrap: 'wrap', alignItems: 'center' }}
            onSubmit={(e) => {
              e.preventDefault()
              save.mutate()
            }}
          >
            <label className="small">
              <input
                type="radio"
                name="schedule-mode"
                checked={mode === 'daily'}
                onChange={() => setMode('daily')}
                data-testid="schedule-daily"
              />{' '}
              Once a day at
            </label>
            <input
              className="input"
              type="time"
              value={at}
              disabled={mode !== 'daily'}
              onChange={(e) => setAt(e.target.value)}
              style={{ width: '8rem' }}
              aria-label="Daily collection time"
              data-testid="schedule-at"
            />
            <span className="faint small">your time ({Intl.DateTimeFormat().resolvedOptions().timeZone})</span>
            <label className="small">
              <input
                type="radio"
                name="schedule-mode"
                checked={mode === 'interval'}
                onChange={() => setMode('interval')}
                data-testid="schedule-interval"
              />{' '}
              Every
            </label>
            <input
              className="input"
              type="number"
              min={5}
              max={10080}
              value={every}
              disabled={mode !== 'interval'}
              onChange={(e) => setEvery(e.target.value)}
              style={{ width: '6rem' }}
              aria-label="Minutes between collections"
              data-testid="schedule-every"
            />
            <span className="small">minutes</span>
            <label className="small">
              <input
                type="radio"
                name="schedule-mode"
                checked={mode === 'off'}
                onChange={() => setMode('off')}
                data-testid="schedule-off"
              />{' '}
              Off
            </label>
            <button
              className="btn btn-sm"
              type="submit"
              disabled={save.isPending}
              data-testid="schedule-save"
            >
              {save.isPending ? 'Saving…' : 'Save schedule'}
            </button>
          </form>
        )}
      </div>
    </section>
  )
}
