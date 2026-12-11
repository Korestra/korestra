// SPDX-License-Identifier: Apache-2.0
import { useQuery } from '@tanstack/react-query'
import { apiFetch } from './session'
import { PRODUCT } from './product'

// What Korestra itself needs — its database, stored files, saved tokens. Local
// mode shows it on Overview; shared mode to the Korestra administrator on
// Administration.

interface DependencyHealth {
  status: 'ok' | 'degraded' | 'unavailable'
  application: string
  dependencies: Record<string, { status: 'ok' | 'degraded' | 'unavailable'; kind: string; detail: string }>
}

async function fetchDependencyHealth(): Promise<DependencyHealth | null> {
  // Local mode exempts this probe from the session; shared mode answers it
  // for the organization the session works in. Failure to reach it is itself
  // a signal — return null, never fake health.
  try {
    const res = await apiFetch('/api/v1/health/dependencies')
    if (!res.ok) return null
    const body = await res.json()
    return body.dependencies ? body : null
  } catch {
    return null
  }
}

/** What each dependency is, in words. */
const DEPENDENCY_NAMES: Record<string, string> = {
  project_store: 'Database',
  evidence_store: 'Stored files',
  credentials: 'Saved tokens',
}

export function DependencyPanel() {
  // Honest per-dependency status: empty/loading/error states are explicit;
  // a failed probe renders "unreachable", never "ok".
  const deps = useQuery({
    queryKey: ['dependency-health'],
    queryFn: fetchDependencyHealth,
    retry: false,
  })
  if (deps.isPending)
    return (
      <section className="card">
        <div className="card-body tight">
          <p className="muted small" aria-busy="true">
            Checking dependencies…
          </p>
        </div>
      </section>
    )
  if (deps.isError || !deps.data)
    return (
      <section className="card">
        <div className="card-body tight">
          <p role="status" className="muted small" data-testid="deps-unreachable">
            Dependency status unreachable — the service may still be starting.
          </p>
        </div>
      </section>
    )
  const entries = Object.entries(deps.data.dependencies)
  const problems = entries.filter(([, d]) => d.status !== 'ok')
  return (
    <section className="card" aria-label="Dependency health" data-testid="deps-panel">
      <div className="card-body tight">
        <div className="row">
          <span className="label" style={{ marginRight: 4 }}>
            {deps.data.status === 'ok' ? `Everything ${PRODUCT} needs is working` : `${PRODUCT} needs attention`}
          </span>
          {entries.map(([name, d]) => (
            <span key={name} className={`pill ${d.status}`} data-testid={`dep-${name}`}>
              <span className="dot" />
              {DEPENDENCY_NAMES[name] ?? name.replace(/_/g, ' ')}
              {d.status === 'ok' ? ' ok' : ` · ${d.status}`}
            </span>
          ))}
        </div>
        {problems.length > 0 && (
          <ul className="hint" style={{ marginBottom: 0 }} data-testid="deps-problems">
            {problems.map(([name, d]) => (
              <li key={name}>
                {DEPENDENCY_NAMES[name] ?? name}: {d.detail}
              </li>
            ))}
          </ul>
        )}
      </div>
    </section>
  )
}
