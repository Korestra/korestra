// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { render, screen, waitFor, within } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { InviteForm, MembersTable } from './OrgAdmin'
// The installation's one project, after the mocks.
import './one-project'

// The screens do not offer what the
// server refuses — demoting or removing the last project admin or the last
// owner — and the invite form's fields say what they are.

function wrap(ui: React.ReactNode) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(<QueryClientProvider client={client}>{ui}</QueryClientProvider>)
}

describe('members', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
  })

  it('the only owner of the organization cannot be demoted or removed from the screen', () => {
    const member = (principal_id: string, email: string, role: string) => ({
      principal_id,
      email,
      display_name: null,
      role,
      status: 'active',
      sign_in: 'password',
      projects: [],
    })
    wrap(
      <MembersTable
        members={[member('p1', 'ana@x.test', 'owner'), member('p2', 'bo@x.test', 'admin')] as never}
        myRole="owner"
        base="/api/v1/org/members"
        onChanged={() => {}}
      />,
    )
    const ana = screen.getByText('ana@x.test').closest('tr')!
    expect((within(ana).getByRole('combobox') as HTMLSelectElement).disabled).toBe(true)
    expect(within(ana).queryByText('Remove')).toBeNull()
    const bo = screen.getByText('bo@x.test').closest('tr')!
    expect(within(bo).getByText('Remove')).toBeTruthy()
  })

  it('the invite form’s fields are labelled', async () => {
    wrap(<InviteForm endpoint="/api/v1/org/invites" mayInviteOwner projects={[{ id: 'p1', name: 'One' }]} />)
    await waitFor(() => expect(screen.getByTestId('invite-form')).toBeTruthy())
    const form = screen.getByTestId('invite-form')
    for (const label of ['Email (optional)', 'Organization role', 'Project']) {
      expect(within(form).getByText(label)).toBeTruthy()
    }
    expect(within(form).getByText('Don’t add to a project')).toBeTruthy()
  })
})
