// SPDX-License-Identifier: Apache-2.0
import { PRODUCT } from './product'
/** What a person calls each kind of source. */
export const PROVIDER_NAMES: Record<string, string> = {
  github: 'GitHub',
  confluence: 'Confluence',
  jira: 'Jira',
  slack: 'Slack',
  google_drive: 'Google Drive',
  google_chat: 'Google Chat',
  upload: 'Upload',
  web: 'Web',
  reference: 'Found by search',
  file: 'Attached file',
  command: 'Command',
  mcp: 'MCP server',
  // The provider value the notes are stored under.
  korestra: `${PRODUCT} notes`,
}

export function providerName(provider: string | undefined | null): string {
  if (!provider) return ''
  return PROVIDER_NAMES[provider] ?? provider
}
