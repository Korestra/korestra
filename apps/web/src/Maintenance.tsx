// SPDX-License-Identifier: Apache-2.0
import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { apiFetch } from './session'
import type { BackupVerification, MaintenanceStatus } from './types'
import { PRODUCT } from './product'

/**
 * Maintenance view: recovery readiness, backups, restore drill and OS
 * startup integration.
 *
 * Two deliberate omissions, both security decisions rather than gaps:
 *
 * 1. **There is no Restore button.** Restoring overwrites the canonical
 *    ledger; a page must not be able to do that with one click while the
 *    service is running. The UI verifies archives (read-only) and shows the
 *    exact CLI command to run with the service stopped.
 *
 * 2. **There is no Install-service button.** Writing an OS unit is an operator
 *    action; the UI previews the unit text and shows the command.
 *
 * Both are surfaced as commands to run, so the owner stays the actor.
 */

async function fetchStatus(): Promise<MaintenanceStatus | null> {
  try {
    const res = await apiFetch('/api/v1/maintenance/status')
    if (!res.ok) return null
    return (await res.json()) as MaintenanceStatus
  } catch {
    return null
  }
}

function formatBytes(n: number | undefined): string {
  if (n === undefined) return '—'
  if (n < 1024) return `${n} B`
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`
  return `${(n / (1024 * 1024)).toFixed(1)} MB`
}

export function MaintenancePanel() {
  const queryClient = useQueryClient()
  const [verification, setVerification] = useState<BackupVerification | null>(null)
  const [unitText, setUnitText] = useState<string | null>(null)
  const [install, setInstall] = useState<string | null>(null)
  const [actionError, setActionError] = useState<string | null>(null)

  const status = useQuery({
    queryKey: ['maintenance-status'],
    queryFn: fetchStatus,
    retry: false,
  })

  const backupMutation = useMutation({
    mutationFn: async () => {
      const res = await apiFetch('/api/v1/maintenance/backup', { method: 'POST' })
      const body = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(body.detail || body.error || `backup failed: ${res.status}`)
      return body
    },
    onSuccess: () => {
      setActionError(null)
      setVerification(null)
      queryClient.invalidateQueries({ queryKey: ['maintenance-status'] })
    },
    onError: (e: Error) => setActionError(e.message),
  })

  const verifyMutation = useMutation({
    mutationFn: async (archive: string) => {
      const res = await apiFetch('/api/v1/maintenance/backups/verify', {
        method: 'POST',
        body: JSON.stringify({ archive }),
      })
      // A failed verification is a RESULT, not a transport error: the body
      // explains why the archive must not be used for recovery.
      return (await res.json()) as BackupVerification
    },
    onSuccess: (v) => {
      setActionError(null)
      setVerification(v)
    },
    onError: (e: Error) => setActionError(e.message),
  })

  const previewMutation = useMutation({
    mutationFn: async () => {
      const res = await apiFetch('/api/v1/maintenance/service/preview', { method: 'POST' })
      const body = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(body.detail || body.error || 'preview unavailable')
      return body as { unit_text: string | null; supported: boolean; manager: string; install_command?: string }
    },
    onSuccess: (b) => {
      setActionError(null)
      setUnitText(b.unit_text ?? `no supported service manager (${b.manager})`)
      setInstall(b.install_command ?? 'korestra service install')
    },
    onError: (e: Error) => setActionError(e.message),
  })

  if (status.isPending)
    return (
      <section className="card">
        <div className="card-body tight">
          <p className="muted small" aria-busy="true">
            Checking backups…
          </p>
        </div>
      </section>
    )

  if (!status.data)
    return (
      <section className="card">
        <div className="card-body tight">
          <p role="status" className="muted small" data-testid="maintenance-unreachable">
            Maintenance status unreachable — the local service may still be starting. No backup
            was taken.
          </p>
        </div>
      </section>
    )

  const s = status.data
  const latest = s.backups.filter((b) => b.readable && b.created_at).map((b) => b.created_at as string).sort().pop()

  return (
    <>
      <div className="page-head">
        <h2 className="page-title">Maintenance</h2>
        <p className="page-sub">Back up {PRODUCT}, check a backup can be restored, and start {PRODUCT} with your computer.</p>
      </div>

      {s.upgrade_needed ? (
        <div className="callout warn" data-testid="upgrade-needed">
          <strong>{PRODUCT}&apos;s data is older than this version.</strong> It is upgraded on the next start and keeps
          its history. Take a backup first.
        </div>
      ) : null}

      <section className="card" aria-label="Backups" data-testid="backups-panel">
        <div className="card-header">
          <div>
            <h2 className="card-title">Backups</h2>
            <p className="card-sub">
              {s.backups.length === 0
                ? 'No backup yet — take one before your next upgrade.'
                : latest
                  ? `Last backup ${when(latest)}.`
                  : `Everything ${PRODUCT} knows: the database and every stored file.`}
            </p>
          </div>
          <button
            type="button"
            className="btn btn-primary btn-sm"
            data-testid="create-backup-button"
            onClick={() => backupMutation.mutate()}
            disabled={backupMutation.isPending || !s.ledger_configured}
          >
            {backupMutation.isPending ? 'Backing up…' : 'Back up now'}
          </button>
        </div>
        <div className="card-body tight">
          {!s.ledger_configured ? (
            <div className="notice" data-testid="backup-unavailable">
              No database is configured, so there is nothing to back up. Start {PRODUCT} with a database first.
            </div>
          ) : null}

          {actionError ? (
            <p role="alert" className="error" data-testid="maintenance-error">
              {actionError}
            </p>
          ) : null}

          {s.backups.length === 0 ? (
            <div className="empty" data-testid="no-backups">
              No backups yet.
            </div>
          ) : (
            s.backups.map((b) => (
              <div key={b.name} className="receipt" data-testid={`backup-${b.name}`}>
                <div className="receipt-head">
                  <div className="receipt-title">
                    <span>{b.readable && b.created_at ? when(b.created_at) : b.name}</span>
                    {b.readable ? (
                      <span className="badge" title={`${b.tables} tables, ${b.evidence_objects} stored files`}>
                        {b.tables} tables · {formatBytes(b.evidence_bytes)} of files
                      </span>
                    ) : (
                      <span className="badge danger" data-testid={`unreadable-${b.name}`} title={b.problem}>
                        cannot be read
                      </span>
                    )}
                  </div>
                  {b.readable ? (
                    <button
                      type="button"
                      className="btn btn-sm"
                      data-testid={`verify-${b.name}`}
                      onClick={() => verifyMutation.mutate(b.name)}
                      disabled={verifyMutation.isPending}
                      title="Check, without restoring anything, that this backup is complete and can be restored"
                    >
                      Check
                    </button>
                  ) : null}
                </div>
              </div>
            ))
          )}

          {verification ? (
            verification.verified ? (
              <div className="notice" role="status" data-testid="verify-ok">
                <strong>This backup can be restored.</strong> Everything in it is complete and matches its
                checksums. Nothing was restored.
                {verification.suppression_tables_present === false && (
                  <>
                    {' '}
                    <strong>But it lacks the record of what was deleted:</strong> restoring it could bring deleted
                    items back.
                  </>
                )}
              </div>
            ) : (
              <p role="alert" className="error" data-testid="verify-failed">
                <strong>This backup cannot be used to restore.</strong> {verification.problem}
              </p>
            )
          ) : null}

          <details className="small" data-testid="restore-note">
            <summary>How to restore a backup</summary>
            <p className="hint">
              Stop {PRODUCT}, then run <code>korestra restore --archive &lt;name&gt;</code> in a terminal. Restoring replaces
              what {PRODUCT} holds now, so this page never does it.
              {s.backup_root ? (
                <>
                  {' '}
                  Backups are kept in <code>{s.backup_root}</code>.
                </>
              ) : null}
            </p>
          </details>
        </div>
      </section>

      <section className="card" aria-label="Start with your computer" data-testid="readiness-panel">
        <div className="card-header">
          <div>
            <h2 className="card-title">Start with your computer</h2>
            <p className="card-sub">
              {s.service.installed
                ? `Set up: ${PRODUCT} starts when you log in.`
                : `Not set up: ${PRODUCT} runs only while you keep it running.`}
            </p>
          </div>
          <span className={`pill ${s.service.installed ? 'ok' : ''}`} data-testid="startup-badge">
            <span className="dot" />
            {s.service.installed ? 'set up' : 'not set up'}
          </span>
        </div>
        <div className="card-body tight">
          {!s.service.installed && (
            <p className="small">
              To set it up, run <code>{install ?? s.service.install_command ?? 'korestra service install'}</code> in a
              terminal.
            </p>
          )}
          <button
            type="button"
            className="btn btn-sm btn-ghost"
            data-testid="service-preview-button"
            onClick={() => (unitText ? setUnitText(null) : previewMutation.mutate())}
            disabled={previewMutation.isPending}
          >
            {previewMutation.isPending ? 'Loading…' : unitText ? 'Hide what it installs' : 'Show what it installs'}
          </button>
          {unitText ? (
            <>
              <p className="hint">
                Run <code>{install ?? s.service.install_command}</code> to install it. It holds no password — the database address stays in a
                private file only you can read.
              </p>
              <pre className="code-block" data-testid="unit-preview">
                {unitText}
              </pre>
            </>
          ) : null}
        </div>
      </section>
    </>
  )
}

/** A date as the rest of the app shows one. */
function when(iso: string): string {
  const d = new Date(iso)
  return Number.isNaN(d.getTime()) ? iso : d.toLocaleString()
}

export default MaintenancePanel
