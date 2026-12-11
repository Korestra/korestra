// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi } from 'vitest'
import { render, screen, waitFor, fireEvent } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MaintenancePanel } from './Maintenance'
import type { MaintenanceStatus } from './types'
import { PRODUCT } from './product'
// The installation's one project, after the mocks.
import './one-project'

// Maintenance UI.
//
// What these tests pin, and why each matters rather than being decoration:
//
// - "No backups yet" must be VISIBLE. An owner who sees a clean-looking
//   maintenance page assumes recovery is possible; the acceptance criterion is
//   about recovery actually working, so absence of a backup is the single most
//   important thing this page can say.
// - A failed verification must render as a refusal. Treating it as success is
//   exactly how an unusable archive becomes a data-loss event.
// - There is deliberately NO restore button: restoring overwrites the
//   canonical ledger and is an operator action with the service stopped. A
//   test pins that, so someone cannot "helpfully" add one later without
//   noticing this decision.
// - An unreadable archive must be listed, not hidden.

function renderPanel() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(
    <QueryClientProvider client={client}>
      <MaintenancePanel />
    </QueryClientProvider>,
  )
}

const baseStatus: MaintenanceStatus = {
  ledger_configured: true,
  schema_version: 8,
  supported_schema_version: 8,
  upgrade_needed: false,
  data_dir: '/home/user/.korestra-data',
  backup_root: '/home/user/.korestra-data/backups',
  backups: [],
  service: {
    manager: 'systemd (user)',
    installed: false,
    unit_path: '/home/user/.config/systemd/user/korestra-local.service',
  },
  restore_note: 'restore is an operator action with the service stopped: `korestra restore --archive <name>`',
}

function stubApi(opts: {
  status?: Partial<MaintenanceStatus>
  onVerify?: () => Response
  onBackup?: () => Response
  calls?: string[]
}) {
  const status = { ...baseStatus, ...opts.status }
  vi.stubGlobal(
    'fetch',
    vi.fn(async (url: string, init?: RequestInit) => {
      const u = String(url)
      const method = init?.method ?? 'GET'
      opts.calls?.push(`${method} ${u}`)
      const json = (b: unknown, s = 200) =>
        new Response(JSON.stringify(b), {
          status: s,
          headers: { 'content-type': 'application/json' },
        })

      if (u === '/api/v1/maintenance/status') return json(status)
      if (u === '/api/v1/maintenance/backups/verify')
        return opts.onVerify?.() ?? json({ verified: true, archive: 'x' })
      if (u === '/api/v1/maintenance/backup')
        return opts.onBackup?.() ?? json({ name: 'korestra-backup-new' }, 201)
      if (u === '/api/v1/maintenance/service/preview')
        return json({ supported: true, manager: 'systemd (user)', unit_text: `[Unit]\nDescription=${PRODUCT}` })
      return json({}, 404)
    }),
  )
}

describe('maintenance view', () => {
  it('says plainly when no backup exists, rather than looking healthy', async () => {
    stubApi({ status: { backups: [] } })
    renderPanel()
    const empty = await screen.findByTestId('no-backups')
    expect(empty.textContent).toMatch(/No backups yet/i)
    expect(screen.getByTestId('backups-panel').textContent).toMatch(/take one before your next upgrade/i)
    // And it must not imply a recoverable state through a stray "verified".
    expect(screen.queryByTestId('verify-ok')).toBeNull()
  })

  it('offers no restore control: overwriting the ledger is not a one-click action', async () => {
    stubApi({
      status: {
        backups: [
          {
            name: 'korestra-backup-20260919T120000Z',
            readable: true,
            created_at: '2026-09-19T12:00:00Z',
            schema_version: 8,
            tables: 24,
            evidence_objects: 3,
            evidence_bytes: 2048,
          },
        ],
      },
    })
    renderPanel()
    await screen.findByTestId('backup-korestra-backup-20260919T120000Z')

    // Verify exists; Restore deliberately does not.
    expect(screen.getByTestId('verify-korestra-backup-20260919T120000Z')).toBeTruthy()
    const buttons = screen.getAllByRole('button').map((b) => b.textContent ?? '')
    expect(buttons.some((t) => /restore/i.test(t))).toBe(false)

    // Instead the page tells the operator what to run, with the service stopped.
    const note = screen.getByTestId('restore-note')
    expect(note.textContent).toMatch(/korestra restore/)
    expect(note.textContent).toMatch(new RegExp(`Stop ${PRODUCT}`))
  })

  it('renders a failed verification as a refusal, never as success', async () => {
    stubApi({
      status: {
        backups: [{ name: 'korestra-backup-bad', readable: true, created_at: 'x', schema_version: 8 }],
      },
      onVerify: () =>
        new Response(
          JSON.stringify({
            verified: false,
            archive: 'korestra-backup-bad',
            problem: 'archive integrity check failed for ledger.sql',
          }),
          { status: 422, headers: { 'content-type': 'application/json' } },
        ),
    })
    renderPanel()
    fireEvent.click(await screen.findByTestId('verify-korestra-backup-bad'))
    const failed = await screen.findByTestId('verify-failed')
    expect(failed.textContent).toMatch(/cannot be used to restore/i)
    expect(screen.queryByTestId('verify-ok')).toBeNull()
  })

  it('shows whether the deletion-suppression tables are in a verified archive', async () => {
    // The recovery risk: an archive without these would resurrect
    // deleted content on restore. The owner must be able to see it.
    stubApi({
      status: {
        backups: [{ name: 'korestra-backup-ok', readable: true, created_at: 'x', schema_version: 8 }],
      },
      onVerify: () =>
        new Response(
          JSON.stringify({
            verified: true,
            archive: 'korestra-backup-ok',
            schema_version: 8,
            tables: ['project_lifecycle', 'claim_tombstones'],
            evidence_objects: 5,
            suppression_tables_present: true,
          }),
          { status: 200, headers: { 'content-type': 'application/json' } },
        ),
    })
    renderPanel()
    fireEvent.click(await screen.findByTestId('verify-korestra-backup-ok'))
    const ok = await screen.findByTestId('verify-ok')
    expect(ok.textContent).toMatch(/can be restored/i)
    // Present: nothing to warn about; the internal table names stay out.
    expect(ok.textContent).not.toMatch(/suppression|lacks the record/i)
    expect(ok.textContent).toMatch(/Nothing was\s+restored/i)
  })

  it('lists an unreadable archive instead of hiding it', async () => {
    stubApi({
      status: {
        backups: [
          { name: 'korestra-backup-broken', readable: false, problem: 'manifest.json missing' },
        ],
      },
    })
    renderPanel()
    expect(await screen.findByTestId('unreadable-korestra-backup-broken')).toBeTruthy()
    // A broken archive must not be offered as verifiable/usable.
    expect(screen.queryByTestId('verify-korestra-backup-broken')).toBeNull()
    // And "no backups" must NOT show — one archive exists, it is just broken.
    expect(screen.queryByTestId('no-backups')).toBeNull()
  })

  it('disables backup and explains why when no ledger is configured', async () => {
    stubApi({ status: { ledger_configured: false, backup_root: null } })
    renderPanel()
    const msg = await screen.findByTestId('backup-unavailable')
    expect(msg.textContent).toMatch(/nothing to back up/i)
    expect(screen.getByTestId('create-backup-button')).toHaveProperty('disabled', true)
  })

  it('surfaces an upgrade-needed state with a take-a-backup-first warning', async () => {
    stubApi({ status: { schema_version: 7, supported_schema_version: 8, upgrade_needed: true } })
    renderPanel()
    const warn = await screen.findByTestId('upgrade-needed')
    expect(warn.textContent).toMatch(/keeps its history/i)
    expect(warn.textContent).toMatch(/backup first/i)
  })

  it('previews the startup unit without installing anything', async () => {
    const calls: string[] = []
    stubApi({ calls })
    renderPanel()
    fireEvent.click(await screen.findByTestId('service-preview-button'))
    const pre = await screen.findByTestId('unit-preview')
    expect(pre.textContent).toMatch(/\[Unit\]/)
    // Preview only: no install request was made.
    await waitFor(() => {
      expect(calls.some((c) => c.includes('/service/preview'))).toBe(true)
    })
    expect(calls.some((c) => /service\/install/.test(c))).toBe(false)
  })

  it('reports an unreachable maintenance API honestly', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => {
        throw new Error('network down')
      }),
    )
    renderPanel()
    const msg = await screen.findByTestId('maintenance-unreachable')
    expect(msg.textContent).toMatch(/No backup was taken/i)
  })
})
