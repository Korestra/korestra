// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it } from 'vitest'
import { render, screen } from '@testing-library/react'
import { ContextMeter } from './ContextMeter'
// The installation's one project, after the mocks.
import './one-project'

// How full the model's context is,
// so a person knows how much is left and whether to compact.
const use = (percent: number, compact_at = 90) => ({
  used_tokens: percent * 5000,
  window_tokens: 500000,
  percent,
  compact_at,
})

describe('context meter', () => {
  it('says how full the context is and how much is left', () => {
    render(<ContextMeter use={use(42)} kind="chat" />)
    const meter = screen.getByTestId('context-meter')
    expect(meter.textContent).toContain('Context 42%')
    expect(meter.getAttribute('data-level')).toBe('ok')
    expect(meter.getAttribute('aria-valuenow')).toBe('42')
    expect(meter.getAttribute('title')).toContain('210K of the 500K tokens')
    expect(meter.getAttribute('title')).toContain('/compact')
    expect(meter.textContent).not.toContain('/compact')
  })

  it('advises /compact in a chat as it nears the compaction mark', () => {
    render(<ContextMeter use={use(80)} kind="chat" />)
    const meter = screen.getByTestId('context-meter')
    expect(meter.getAttribute('data-level')).toBe('high')
    expect(meter.textContent).toContain('/compact')
  })

  it('a project agent run shows its peak and where it compacts', () => {
    render(<ContextMeter use={use(55, 80)} kind="agent" peak={71} />)
    const meter = screen.getByTestId('context-meter')
    expect(meter.textContent).toContain('Context 55%')
    expect(meter.textContent).toContain('peak 71%')
    expect(meter.getAttribute('title')).toContain('compacts its context at 80%')
  })

  it('says a compacted chat starts small, and nothing before a first reply', () => {
    const { rerender } = render(<ContextMeter use={use(95)} kind="chat" compacted />)
    expect(screen.getByTestId('context-meter').textContent).toContain('compacted')
    rerender(<ContextMeter use={null} kind="chat" />)
    expect(screen.queryByTestId('context-meter')).toBeNull()
  })
})
