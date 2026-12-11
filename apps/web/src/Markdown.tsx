// SPDX-License-Identifier: Apache-2.0
import type { ReactNode } from 'react'
import { CodeView, MathView, MermaidView, SvgView } from './RichBlocks'

/** Where a caller's own node goes (a section's citation buttons): private-use
 *  characters around a number, never produced by a model's text (callers
 *  strip them from it). */
export const SLOT_OPEN = ''
export const SLOT_CLOSE = ''
export const slotMark = (n: number) => `${SLOT_OPEN}${n}${SLOT_CLOSE}`

export interface Renderers {
  /** Draws a citation mark (`M1`, `L7fq2m9xa`, `C:1a2b…`); default: a small grey chip. */
  cite?: (id: string) => ReactNode
  /** Draws slot `n`. */
  slot?: (n: number) => ReactNode
  /** Draws an image the reply holds, by its id (`![caption](L…)`).
   *  An image address is
   *  never loaded: it is shown as a link. */
  image?: (id: string, alt: string) => ReactNode
}

const LIVE_ID = /^L[0-9a-hjkmnp-tv-z]{8,52}$/

const INLINE = new RegExp(
  [
    `${SLOT_OPEN}(?<slot>\\d+)${SLOT_CLOSE}`,
    '``(?<code2>(?:[^`\\n]|`(?!`))+?)``',
    '`(?<code>[^`\\n]+)`',
    '(?<br><br\\s*/?>)',
    // Math: `$$…$$`, `\\(…\\)`, and `$…$`
    // only as TeX writes it — no space inside either `$`, the closing one not
    // before a digit — so "$5 to $10" and "$HOME" stay text.
    '\\$\\$(?<mathd>[^$\\n]+?)\\$\\$',
    '(?<!\\\\)\\$(?![\\s$])(?<math>[^$\\n]+?)(?<![\\s\\\\])\\$(?!\\d)',
    '\\\\\\((?<math2>[^\\n]+?)\\\\\\)',
    '\\*\\*\\*(?<bi>[^*\\n]+)\\*\\*\\*',
    '\\*\\*(?<bold>[^*\\n]+)\\*\\*',
    '(?<![A-Za-z0-9_])__(?<bold2>[^_\\n]+)__(?![A-Za-z0-9_])',
    '~~(?<del>[^~\\n]+)~~',
    '!\\[(?<alt>[^\\]\\n]*)\\]\\((?<src>(?:[^()\\s]|\\([^()\\s]*\\))+)\\)',
    '\\[(?<label>[^\\]\\n]+)\\]\\((?<href>(?:[^()\\s]|\\([^()\\s]*\\))+)\\)',
    // `M1`, `S12`, a stable live id (`L` + Crockford base32), `C:1a2b…`
    '\\[(?<cite>(?:[A-Z]{1,3}\\d{1,4})|(?:L[0-9a-hjkmnp-tv-z]{8,52})|(?:C:[0-9a-f]{4,64}))\\]',
    '<(?<angle>https?://[^\\s>]+)>',
    // A bare address, without the punctuation that ends its sentence.
    '(?<![\\w/@(\\[="\'`])(?<bare>https?://[^\\s<>()\\[\\]`]*[^\\s<>()\\[\\]`.,;:!?\'"*_~])',
    '\\*(?<em>[^*\\s](?:[^*\\n]*[^*\\s])?)\\*',
    '(?<![A-Za-z0-9])_(?<em2>[^_\\s](?:[^_\\n]*[^_\\s])?)_(?![A-Za-z0-9])',
  ].join('|'),
  'g',
)

const ENTITIES: Record<string, string> = { amp: '&', lt: '<', gt: '>', quot: '"', apos: "'", nbsp: ' ' }
/** The few HTML entities models write in prose, as the characters they stand for. */
function decode(text: string): string {
  return text.replace(/&(#x[0-9a-f]{1,6}|#\d{1,7}|[a-z]{2,6});/gi, (whole, name: string) => {
    if (name[0] === '#') {
      const code = name[1] === 'x' || name[1] === 'X' ? parseInt(name.slice(2), 16) : parseInt(name.slice(1), 10)
      return code > 0 && code < 0x110000 ? String.fromCodePoint(code) : whole
    }
    return ENTITIES[name.toLowerCase()] ?? whole
  })
}

/** Only links a person can safely follow (`http:` / `https:`). */
export function safeHref(href?: string | null): string | null {
  if (!href) return null
  try {
    const url = new URL(href)
    return url.protocol === 'https:' || url.protocol === 'http:' ? url.href : null
  } catch {
    return null
  }
}

function link(k: number, href: string, label: ReactNode, inLink = false): ReactNode {
  if (inLink) return <span key={k}>{label}</span>
  const safe = safeHref(href)
  return safe ? (
    <a key={k} href={safe} target="_blank" rel="noopener noreferrer">
      {label}
    </a>
  ) : (
    <span key={k}>{label}</span>
  )
}

/** Inline Markdown as React nodes (text nodes only — never HTML; typeset math
 *  and coloured code are the only markup, written by their own libraries). */
export function inline(text: string, r: Renderers = {}, inLink = false): ReactNode[] {
  const out: ReactNode[] = []
  let last = 0
  let key = 0
  for (const m of text.matchAll(INLINE)) {
    const g = m.groups ?? {}
    const at = m.index ?? 0
    if (at > last) out.push(decode(text.slice(last, at)))
    last = at + m[0].length
    const k = key++
    if (g.slot !== undefined) out.push(<span key={k}>{r.slot ? r.slot(Number(g.slot)) : null}</span>)
    else if (g.code2 !== undefined) out.push(<code key={k}>{g.code2.trim()}</code>)
    else if (g.code !== undefined) out.push(<code key={k}>{g.code}</code>)
    else if (g.br !== undefined) out.push(<br key={k} />)
    else if (g.mathd !== undefined) out.push(<MathView key={k} tex={g.mathd} display />)
    else if (g.math !== undefined || g.math2 !== undefined)
      out.push(<MathView key={k} tex={(g.math ?? g.math2) as string} display={false} />)
    else if (g.bi !== undefined)
      out.push(
        <strong key={k}>
          <em>{inline(g.bi, r, inLink)}</em>
        </strong>,
      )
    else if (g.bold !== undefined || g.bold2 !== undefined)
      out.push(<strong key={k}>{inline((g.bold ?? g.bold2) as string, r, inLink)}</strong>)
    else if (g.del !== undefined) out.push(<del key={k}>{inline(g.del, r, inLink)}</del>)
    else if (g.src !== undefined) {
      const alt = g.alt ?? ''
      if (LIVE_ID.test(g.src)) {
        out.push(<span key={k}>{r.image ? r.image(g.src, alt) : `[image: ${alt || g.src}]`}</span>)
      } else {
        // Never loaded: a model could put what it read into an image address.
        out.push(link(k, g.src, `[image: ${alt || 'link'}]`, inLink))
      }
    } else if (g.href !== undefined) out.push(link(k, g.href, inline(g.label ?? '', r, true), inLink))
    else if (g.cite !== undefined)
      out.push(
        r.cite ? (
          <span key={k}>{r.cite(g.cite)}</span>
        ) : (
          <span key={k} className="cite-inline">
            {g.cite}
          </span>
        ),
      )
    else if (g.angle !== undefined || g.bare !== undefined) {
      const href = (g.angle ?? g.bare) as string
      out.push(link(k, href, href, inLink))
    } else if (g.em !== undefined || g.em2 !== undefined)
      out.push(<em key={k}>{inline((g.em ?? g.em2) as string, r, inLink)}</em>)
  }
  if (last < text.length) out.push(decode(text.slice(last)))
  return out
}

const LIST_ITEM = /^(\s*)([-*•+]|\d+[.)])\s+(.*)$/
const HEADING = /^(#{1,6})\s+(.*)$/
/** A fence of three or more backticks or tildes, and its language. */
const FENCE = /^(\s*)(`{3,}|~{3,})\s*([^`]*)$/
/** Display math: `$$`, `\\[`. */
const MATH_OPEN = /^\s*(\$\$|\\\[)\s*(.*)$/
const RULE = /^\s*(?:-{3,}|\*{3,}|_{3,})\s*$/
const TABLE_DIVIDER = /^\s*\|?\s*:?-{2,}:?\s*(?:\|\s*:?-{2,}:?\s*)*\|?\s*$/
const QUOTE = /^\s*>\s?(.*)$/

interface ListItem {
  text: string
  children: ListBlock[]
}
interface ListBlock {
  kind: 'list'
  ordered: boolean
  start: number
  items: ListItem[]
}
type Block =
  | { kind: 'p'; lines: string[] }
  | ListBlock
  | { kind: 'h'; level: number; text: string }
  | { kind: 'code'; lang: string; code: string }
  | { kind: 'math'; tex: string }
  | { kind: 'rule' }
  | { kind: 'quote'; text: string }
  | { kind: 'table'; head: string[]; align: string[]; rows: string[][] }

/** A table row's cells: split on `|`, but not on `\|` or one inside `code`. */
function cells(line: string): string[] {
  let t = line.trim()
  if (t.startsWith('|')) t = t.slice(1)
  if (t.endsWith('|') && !t.endsWith('\\|')) t = t.slice(0, -1)
  const out: string[] = []
  let cell = ''
  let inCode = false
  for (let i = 0; i < t.length; i++) {
    const c = t[i]
    if (c === '\\' && t[i + 1] === '|') {
      cell += '|'
      i++
    } else if (c === '`') {
      inCode = !inCode
      cell += c
    } else if (c === '|' && !inCode) {
      out.push(cell.trim())
      cell = ''
    } else cell += c
  }
  out.push(cell.trim())
  return out
}

/** List lines (and lines continuing them) from `lines[i]` on, as nested lists. */
function parseList(lines: string[], i: number): [ListBlock, number] {
  const root: ListBlock = { kind: 'list', ordered: false, start: 1, items: [] }
  // Each open list and the indent of its items.
  const stack: Array<{ list: ListBlock; indent: number }> = []
  let j = i
  while (j < lines.length) {
    const line = lines[j]
    const m = LIST_ITEM.exec(line)
    if (m) {
      const indent = m[1].replace(/\t/g, '    ').length
      const number = /^\d+/.exec(m[2])
      const ordered = number !== null
      while (stack.length > 0 && indent < stack[stack.length - 1].indent) stack.pop()
      let top = stack[stack.length - 1]
      if (!top) {
        root.ordered = ordered
        root.start = number ? Number(number[0]) : 1
        stack.push({ list: root, indent })
        top = stack[0]
      } else if (indent > top.indent) {
        const parent = top.list.items[top.list.items.length - 1]
        const child: ListBlock = { kind: 'list', ordered, start: number ? Number(number[0]) : 1, items: [] }
        if (parent) parent.children.push(child)
        stack.push({ list: child, indent })
        top = stack[stack.length - 1]
      } else if (top.list.ordered !== ordered && stack.length === 1 && top.list.items.length > 0) {
        break // a different kind of list starts: a new block
      }
      top.list.items.push({ text: m[3], children: [] })
      j++
      continue
    }
    // A line right under an item (no blank line) continues it.
    if (line.trim() && !FENCE.test(line) && !HEADING.test(line.trim()) && stack.length > 0) {
      const list = stack[stack.length - 1].list
      list.items[list.items.length - 1].text += ` ${line.trim()}`
      j++
      continue
    }
    break
  }
  return [root, j]
}

function parse(text: string): Block[] {
  const lines = text.split('\n').map((l) => l.replace(/\s+$/, ''))
  const blocks: Block[] = []
  let para: string[] = []
  const flush = () => {
    if (para.length) blocks.push({ kind: 'p', lines: para })
    para = []
  }
  let i = 0
  while (i < lines.length) {
    const line = lines[i]
    const fence = FENCE.exec(line)
    if (fence) {
      flush()
      const [, indent, marks, info] = fence
      // Closed by the same character, at least as many times.
      const close = new RegExp(`^\\s*${marks[0] === '`' ? '`' : '~'}{${marks.length},}\\s*$`)
      const code: string[] = []
      i++
      while (i < lines.length && !close.test(lines[i])) {
        // A fence inside a list item: its lines lose the item's indent.
        const l = lines[i++]
        code.push(l.startsWith(indent) ? l.slice(indent.length) : l.trimStart())
      }
      i++ // the closing fence (or the end)
      const lang = info.trim().split(/\s+/)[0] ?? ''
      if (/^(math|latex|tex|katex)$/i.test(lang)) blocks.push({ kind: 'math', tex: code.join('\n') })
      else blocks.push({ kind: 'code', lang, code: code.join('\n') })
      continue
    }
    const math = MATH_OPEN.exec(line)
    if (math) {
      const closer = math[1] === '$$' ? '$$' : '\\]'
      const rest = math[2]
      if (rest.endsWith(closer) && rest.length > closer.length - 1) {
        // `$$ … $$` on one line.
        flush()
        blocks.push({ kind: 'math', tex: rest.slice(0, -closer.length).trim() })
        i++
        continue
      }
      const tex: string[] = rest ? [rest] : []
      let j = i + 1
      while (j < lines.length && !lines[j].trim().endsWith(closer)) tex.push(lines[j++])
      if (j < lines.length) {
        const tail = lines[j].trim().slice(0, -closer.length).trim()
        if (tail) tex.push(tail)
        flush()
        blocks.push({ kind: 'math', tex: tex.join('\n') })
        i = j + 1
        continue
      }
    }
    if (!line.trim()) {
      flush()
      i++
      continue
    }
    const heading = HEADING.exec(line.trim())
    if (heading) {
      flush()
      blocks.push({ kind: 'h', level: heading[1].length, text: heading[2].replace(/\s+#+\s*$/, '') })
      i++
      continue
    }
    if (RULE.test(line) && para.length === 0) {
      blocks.push({ kind: 'rule' })
      i++
      continue
    }
    if (line.includes('|') && i + 1 < lines.length && TABLE_DIVIDER.test(lines[i + 1]) && lines[i + 1].includes('-')) {
      flush()
      const head = cells(line)
      const align = cells(lines[i + 1]).map((c) =>
        c.startsWith(':') && c.endsWith(':') ? 'center' : c.endsWith(':') ? 'right' : '',
      )
      const rows: string[][] = []
      i += 2
      while (i < lines.length && lines[i].trim() && lines[i].includes('|')) rows.push(cells(lines[i++]))
      blocks.push({ kind: 'table', head, align, rows })
      continue
    }
    if (QUOTE.test(line)) {
      flush()
      const quoted: string[] = []
      while (i < lines.length && QUOTE.test(lines[i])) quoted.push(QUOTE.exec(lines[i++])![1])
      blocks.push({ kind: 'quote', text: quoted.join('\n') })
      continue
    }
    if (LIST_ITEM.test(line)) {
      flush()
      const [list, next] = parseList(lines, i)
      blocks.push(list)
      i = next
      continue
    }
    para.push(line.trim())
    i++
  }
  flush()
  return blocks
}

function List({ list, r, tail }: { list: ListBlock; r: Renderers; tail?: ReactNode }) {
  const items = list.items.map((it, j) => {
    const last = j === list.items.length - 1
    const nested = it.children.length > 0
    // `- [ ]` / `- [x]`: a task, ticked or not.
    const task = /^\[( |x|X)\]\s+(.*)$/.exec(it.text)
    return (
      <li key={j} className={task ? 'md-task' : undefined}>
        {task && <input type="checkbox" disabled checked={task[1] !== ' '} aria-label={task[1] !== ' ' ? 'done' : 'to do'} />}
        {inline(task ? task[2] : it.text, r)}
        {last && !nested && tail}
        {it.children.map((c, n) => (
          <List key={n} list={c} r={r} tail={last && n === it.children.length - 1 ? tail : undefined} />
        ))}
      </li>
    )
  })
  // A numbered item shown on its own keeps its number.
  return list.ordered ? <ol start={list.start}>{items}</ol> : <ul>{items}</ul>
}

/**
 * Markdown as React: headings, paragraphs, bullet and numbered lists (nested
 * by indentation), tables, fenced code, block quotes, rules, `code`, **bold**,
 * *italics*, ~~strikethrough~~ and http(s) links. `tail` (citation marks)
 * goes at the end of the last block. Nothing is ever inserted as HTML.
 */
const MAX_QUOTE_DEPTH = 8

export default function Markdown({
  text,
  tail,
  cite,
  slot,
  image,
  depth = 0,
}: { text: string; tail?: ReactNode; depth?: number } & Renderers) {
  const r: Renderers = { cite, slot, image }
  const blocks = parse(text)
  return (
    <>
      {blocks.map((b, i) => {
        const end = i === blocks.length - 1 ? tail : null
        switch (b.kind) {
          case 'h': {
            // Headings sit under the page's own title, so they start at h3.
            const Tag = (['h3', 'h4', 'h5', 'h6', 'h6', 'h6'] as const)[b.level - 1]
            return (
              <Tag key={i}>
                {inline(b.text, r)}
                {end}
              </Tag>
            )
          }
          case 'list':
            return <List key={i} list={b} r={r} tail={end ?? undefined} />
          case 'code': {
            const lang = b.lang.toLowerCase()
            const svg = lang === 'svg' || (lang === 'xml' && /^\s*<svg[\s>]/i.test(b.code))
            return (
              <div key={i} className="md-code">
                {lang === 'mermaid' ? (
                  <MermaidView code={b.code} />
                ) : svg ? (
                  <SvgView code={b.code} />
                ) : (
                  <CodeView code={b.code} lang={b.lang} />
                )}
                {end}
              </div>
            )
          }
          case 'math':
            return (
              <div key={i} className="md-math-block">
                <MathView tex={b.tex} display />
                {end}
              </div>
            )
          case 'rule':
            return (
              <div key={i}>
                <hr />
                {end}
              </div>
            )
          case 'quote':
            return (
              <blockquote key={i} className="md-quote">
                {depth < MAX_QUOTE_DEPTH ? (
                  <Markdown text={b.text} tail={end ?? undefined} cite={cite} slot={slot} image={image} depth={depth + 1} />
                ) : (
                  <p>
                    {inline(b.text, r)}
                    {end}
                  </p>
                )}
              </blockquote>
            )
          case 'table':
            return (
              <div key={i} className="md-table-wrap">
                <table className="md-table">
                  <thead>
                    <tr>
                      {b.head.map((h, c) => (
                        <th key={c} style={b.align[c] ? { textAlign: b.align[c] as 'right' | 'center' } : undefined}>
                          {inline(h, r)}
                        </th>
                      ))}
                    </tr>
                  </thead>
                  <tbody>
                    {b.rows.map((row, n) => (
                      <tr key={n}>
                        {b.head.map((_, c) => (
                          <td key={c} style={b.align[c] ? { textAlign: b.align[c] as 'right' | 'center' } : undefined}>
                            {inline(row[c] ?? '', r)}
                          </td>
                        ))}
                      </tr>
                    ))}
                  </tbody>
                </table>
                {end}
              </div>
            )
          default:
            return (
              <p key={i}>
                {inline(b.lines.join(' '), r)}
                {end}
              </p>
            )
        }
      })}
      {blocks.length === 0 && tail}
    </>
  )
}
