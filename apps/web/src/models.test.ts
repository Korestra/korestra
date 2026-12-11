// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it } from 'vitest'
import { modelMeta, modelName, prettyModel } from './models'
// The installation's one project, after the mocks.
import './one-project'

// A model is shown by its name —
// the provider's label, else its id made readable (as the server does).
describe('model names', () => {
  it('reads an id as a name when no list names it', () => {
    expect(prettyModel('x-ai/grok-4.7')).toBe('Grok 4.7')
    expect(prettyModel('inclusionai/ling-3.0-flash-vl:free')).toBe('Ling 3.0 Flash VL (free)')
    expect(prettyModel('us.anthropic.claude-opus-4-5-20251101-v1:0')).toBe('Claude Opus 4.5')
    expect(prettyModel('deepseek/deepseek-v4.1-flash')).toBe('Deepseek V4.1 Flash')
    expect(prettyModel('gpt-5.6')).toBe('GPT 5.6')
  })

  it('prefers the provider’s label', () => {
    expect(modelName('x-ai/grok-4.7', 'SpaceXAI: Grok 4.7')).toBe('SpaceXAI: Grok 4.7')
    expect(modelName(null)).toBe('')
  })

  it('says a model’s window, most written and price', () => {
    expect(
      modelMeta({ id: 'm', context_tokens: 500000, max_output_tokens: 450000, prices: { input: 2, output: 6 } }),
    ).toBe('500K tokens · writes up to 450K · $2.00 in / $6.00 out per M')
  })
})
