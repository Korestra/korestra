// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it } from 'vitest'
import { guessLink } from './Projects'
// The installation's one project, after the mocks.
import './one-project'

// Shared-mode e2e: the New project form called a Confluence
// folder link a "space" and a Jira search link "not recognized", although
// the server reads both as exactly what they point at.
describe('guessLink', () => {
  it('names a Confluence folder and page as what they are', () => {
    expect(guessLink('https://acme.atlassian.net/wiki/spaces/WIKI/folder/10551298')).toBe(
      'Atlassian · Confluence folder 10551298 in space WIKI',
    )
    expect(guessLink('https://acme.atlassian.net/wiki/spaces/WIKI/pages/42/Title')).toBe(
      'Atlassian · Confluence page in space WIKI',
    )
    expect(guessLink('https://acme.atlassian.net/wiki/spaces/WIKI/overview')).toBe('Atlassian · Confluence space WIKI')
  })

  it('names Jira searches, filters and boards', () => {
    expect(guessLink('https://acme.atlassian.net/issues/?jql=labels%3Dkorestra-e2e-orion')).toBe(
      'Atlassian · Jira search labels=korestra-e2e-orion',
    )
    expect(guessLink('https://acme.atlassian.net/issues/?filter=10021')).toBe('Atlassian · Jira filter 10021')
    expect(guessLink('https://acme.atlassian.net/jira/software/projects/PAY/boards/7')).toBe(
      'Atlassian · Jira board 7 in project PAY',
    )
  })
})
