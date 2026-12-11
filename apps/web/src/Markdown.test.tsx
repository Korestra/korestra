// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi } from 'vitest'
import { fireEvent, render, screen, waitFor } from '@testing-library/react'
import Markdown from './Markdown'
// The installation's one project, after the mocks.
import './one-project'

describe('Markdown', () => {
  it('has a copy button on each code block that copies exactly the code', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(navigator, 'clipboard', { value: { writeText }, configurable: true })
    render(<Markdown text={'```sh\nmake build\n\nmake test\n```'} />)
    fireEvent.click(screen.getByRole('button', { name: 'Copy code' }))
    await waitFor(() => expect(writeText).toHaveBeenCalledWith('make build\n\nmake test'))
    expect(await screen.findByText('Copied')).toBeTruthy()
  })

  // An image the reply
  // shows is drawn by the caller from its id; an address is never loaded.
  it('hands an image id to the caller and never loads an image address', () => {
    const seen: string[] = []
    const { container } = render(
      <Markdown
        text={'The flow:\n\n![The refund flow](Labcdefgh2)\n\n![tracker](https://evil.example/p.png?d=secret)'}
        image={(id, alt) => {
          seen.push(`${id}|${alt}`)
          return <span data-testid="drawn-image">{alt}</span>
        }}
      />,
    )
    expect(seen).toEqual(['Labcdefgh2|The refund flow'])
    expect(screen.getByTestId('drawn-image').textContent).toBe('The refund flow')
    expect(container.querySelector('img')).toBeNull()
    const link = screen.getByRole('link', { name: /tracker/ })
    expect(link.getAttribute('href')).toBe('https://evil.example/p.png?d=secret')
  })

  it('renders headings, lists and citation marks as text, never as HTML', () => {
    const { container } = render(
      <Markdown text={'# Overview\n- Orders use MongoDB [C:8e931a3e]\n- <b>not bold</b>'} />,
    )
    expect(screen.getByRole('heading', { name: 'Overview' })).toBeTruthy()
    expect(screen.getByText('C:8e931a3e').className).toContain('cite-inline')
    expect(container.querySelector('b')).toBeNull()
    expect(screen.getByText('<b>not bold</b>')).toBeTruthy()
  })

  it('keeps a numbered item’s number and joins a wrapped line to its item', () => {
    const { container } = render(<Markdown text={'3. Tokens expire after an hour\nand must be renewed'} />)
    const ol = container.querySelector('ol')!
    expect(ol.getAttribute('start')).toBe('3')
    expect(ol.querySelectorAll('li')).toHaveLength(1)
    expect(ol.textContent).toBe('Tokens expire after an hour and must be renewed')
  })

  // What models write —
  // tables, links, emphasis, code blocks, quotes, nested lists — is drawn,
  // still as text nodes only.
  it('draws tables, safe links, emphasis, code blocks, quotes, rules and nested lists', () => {
    const text = [
      'Plants compared:',
      '',
      '| Plant | Opens |',
      '|---|---:|',
      '| Rajkot | *March* |',
      '| Surat | ~~May~~ June |',
      '',
      'See [the runbook](https://wiki.example.com/runbook) or [this](javascript:alert(1)).',
      '',
      '```sh',
      'make build',
      '',
      'make test',
      '```',
      '',
      '> quoted _words_',
      '',
      '---',
      '',
      '- orders',
      '  - desk',
      '- refunds',
    ].join('\n')
    const { container } = render(<Markdown text={text} />)
    const table = container.querySelector('table')!
    expect([...table.querySelectorAll('th')].map((th) => th.textContent)).toEqual(['Plant', 'Opens'])
    expect(table.querySelectorAll('tbody tr')).toHaveLength(2)
    expect(table.querySelector('tbody td em')?.textContent).toBe('March')
    expect(table.querySelector('del')?.textContent).toBe('May')
    const links = container.querySelectorAll('a')
    expect(links).toHaveLength(1)
    expect(links[0].getAttribute('href')).toBe('https://wiki.example.com/runbook')
    expect(links[0].getAttribute('rel')).toBe('noopener noreferrer')
    expect(container.textContent).toContain('this')
    expect(container.querySelector('pre code')?.textContent).toBe('make build\n\nmake test')
    expect(container.querySelector('blockquote em')?.textContent).toBe('words')
    expect(container.querySelector('hr')).toBeTruthy()
    const outer = container.querySelector('ul')!
    expect(outer.children).toHaveLength(2)
    expect(outer.querySelector('li ul li')?.textContent).toBe('desk')
    expect(container.querySelector('script')).toBeNull()
  })

  it('draws citation marks and slots with the renderers it is given', () => {
    const { container } = render(
      <Markdown
        text={'Refunds run nightly [M1][S2].\n\n- one \uE0000\uE001\n- two'}
        cite={(id) => <sup data-testid={`cite-${id}`}>{id === 'M1' ? 1 : 2}</sup>}
        slot={(n) => <span data-testid={`slot-${n}`} />}
      />,
    )
    expect(screen.getByTestId('cite-M1').textContent).toBe('1')
    expect(screen.getByTestId('cite-S2').textContent).toBe('2')
    expect(container.querySelector('li [data-testid="slot-0"]')).toBeTruthy()
    expect(container.textContent).not.toContain('[M1]')
  })

  it('draws a stable live id (L + 8 base32 characters) as a citation, not a word in brackets', () => {
    const { container } = render(
      <Markdown text={'Serde converts types [Ldxf7qgm0]. See [Laboratory].'} cite={(id) => <sup data-testid={`cite-${id}`}>1</sup>} />,
    )
    expect(screen.getByTestId('cite-Ldxf7qgm0')).toBeTruthy()
    expect(container.textContent).not.toContain('[Ldxf7qgm0]')
    expect(container.textContent).toContain('[Laboratory]')
  })

  // What models write.
  it('draws task lists, bare links, line breaks in cells and every bold and italic form', () => {
    const { container } = render(
      <Markdown
        text={[
          '- [x] Migrate the schema',
          '- [ ] Rotate the key',
          '',
          'See https://example.com/docs. and <https://example.org/a>',
          '',
          'This is __bold__, ***both*** and &lt;tag&gt;.',
          '',
          '| Step | Notes |',
          '| --- | --- |',
          '| one | first<br>second |',
          '| a \\| b | `x | y` |',
        ].join('\n')}
      />,
    )
    const boxes = container.querySelectorAll('input[type=checkbox]')
    expect(boxes.length).toBe(2)
    expect((boxes[0] as HTMLInputElement).checked).toBe(true)
    expect((boxes[1] as HTMLInputElement).checked).toBe(false)
    expect(screen.queryByText(/\[x\]/)).toBeNull()
    const links = [...container.querySelectorAll('a')].map((a) => a.getAttribute('href'))
    expect(links).toEqual(['https://example.com/docs', 'https://example.org/a'])
    expect(container.querySelector('strong')?.textContent).toBe('bold')
    expect(container.querySelector('strong em, em strong')?.textContent).toBe('both')
    expect(container.textContent).toContain('<tag>')
    const cells = [...container.querySelectorAll('td')]
    expect(cells[1].querySelector('br')).not.toBeNull()
    expect(cells[2].textContent).toBe('a | b')
    expect(cells[3].textContent).toBe('x | y')
  })

  it('keeps dollar amounts and shell variables as text, and typesets math', async () => {
    const { container } = render(
      <Markdown text={'It costs $5 to $10 and $HOME is set.\n\nThe area is $\\pi r^2$.\n\n$$\nE = mc^2\n$$'} />,
    )
    expect(container.textContent).toContain('$5 to $10')
    expect(container.textContent).toContain('$HOME is set')
    await waitFor(() => expect(container.querySelectorAll('[data-testid=md-math]').length).toBe(2))
    expect(container.querySelector('.md-math--display .katex-display')).not.toBeNull()
  })

  it('opens fences of tildes or longer backticks, and colours code in a known language', async () => {
    const { container } = render(
      <Markdown text={'~~~python\nprint(1)\n~~~\n\n````md\n```js\nx\n```\n````'} />,
    )
    const codes = container.querySelectorAll('pre code')
    expect(codes.length).toBe(2)
    expect(codes[1].textContent).toBe('```js\nx\n```')
    await waitFor(() => expect(container.querySelector('pre code.hljs .hljs-built_in, pre code.hljs span')).not.toBeNull())
    expect(container.querySelector('pre code.hljs')?.textContent).toBe('print(1)')
  })

  it('draws SVG as an image, and shows a diagram it cannot draw as its source', async () => {
    const { container } = render(
      <Markdown
        text={'```svg\n<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect width="10" height="10"/></svg>\n```\n\n```mermaid\nflowchart TD\n  A --> B\n```'}
      />,
    )
    const img = container.querySelector('img[data-testid=md-svg]') as HTMLImageElement
    expect(img.src.startsWith('data:image/svg+xml')).toBe(true)
    expect(container.querySelector('svg rect')).toBeNull()
    // jsdom cannot lay out a diagram: its source stays readable.
    await waitFor(() => expect(container.textContent).toMatch(/Could not draw this diagram|Drawing the diagram/))
    expect(container.textContent).toContain('A --> B')
  })
})
