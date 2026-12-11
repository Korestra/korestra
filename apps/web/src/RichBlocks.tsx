// SPDX-License-Identifier: Apache-2.0
import { useEffect, useId, useRef, useState } from 'react'
import CopyButton from './Copy'

// What a model's reply may hold beyond plain Markdown:
// diagrams (Mermaid, SVG),
// math (TeX) and coloured code. Each library loads only when a reply needs
// it. The reply is untrusted text: Mermaid runs in its strict mode (labels
// sanitized, init directives stripped so themeCSS/htmlLabels cannot be
// injected), KaTeX without `trust` (no links, no HTML), highlight.js escapes
// the code, and an SVG is drawn as an image (no scripts, nothing loaded from
// elsewhere).

const dark = () =>
  typeof window !== 'undefined' && !!window.matchMedia?.('(prefers-color-scheme: dark)').matches

/** Strip Mermaid `%%{...}%%` directives so untrusted text cannot inject `themeCSS` or enable `htmlLabels`. */
function stripMermaidDirectives(code: string): string {
  return code.replace(/%%\{[\s\S]*?\}%%/g, '')
}

type Mermaid = (typeof import('mermaid'))['default']
let mermaidReady: Promise<Mermaid> | null = null
function loadMermaid(): Promise<Mermaid> {
  mermaidReady ??= import('mermaid')
    .then(({ default: mermaid }) => {
      mermaid.initialize({
        startOnLoad: false,
        securityLevel: 'strict',
        secure: ['secure', 'securityLevel', 'startOnLoad', 'maxTextSize', 'themeCSS', 'flowchart', 'htmlLabels'],
        theme: dark() ? 'dark' : 'default',
        flowchart: { htmlLabels: false },
        fontFamily: 'inherit',
      })
      return mermaid
    })
    .catch((e) => {
      mermaidReady = null
      throw e
    })
  return mermaidReady
}

type Katex = (typeof import('katex'))['default']
let katexReady: Promise<Katex> | null = null
function loadKatex(): Promise<Katex> {
  katexReady ??= Promise.all([import('katex'), import('katex/dist/katex.min.css')])
    .then(([k]) => k.default)
    .catch((e) => {
      katexReady = null
      throw e
    })
  return katexReady
}

type Hljs = (typeof import('highlight.js/lib/common'))['default']
let hljsReady: Promise<Hljs> | null = null
function loadHljs(): Promise<Hljs> {
  hljsReady ??= import('highlight.js/lib/common')
    .then((m) => m.default)
    .catch((e) => {
      hljsReady = null
      throw e
    })
  return hljsReady
}

/** Code longer than this is shown plain: colouring it would stall the page. */
const MAX_HIGHLIGHT = 100_000

function Bar({
  label,
  code,
  copyTitle = 'Copy the source',
  children,
}: {
  label: string
  code: string
  copyTitle?: string
  children?: React.ReactNode
}) {
  return (
    <div className="md-code-bar">
      <span className="md-code-lang">{label}</span>
      <span className="md-code-actions">
        {children}
        <CopyButton text={code} label="Copy" title={copyTitle} />
      </span>
    </div>
  )
}

/** A fenced code block, coloured when its language is known. */
export function CodeView({ code, lang }: { code: string; lang: string }) {
  const [html, setHtml] = useState<string | null>(null)
  useEffect(() => {
    setHtml(null)
    if (!lang || code.length > MAX_HIGHLIGHT) return
    let live = true
    loadHljs()
      .then((hljs) => {
        const name = lang.toLowerCase()
        if (live && hljs.getLanguage(name)) setHtml(hljs.highlight(code, { language: name, ignoreIllegals: true }).value)
      })
      .catch(() => {
        // Plain code stays.
      })
    return () => {
      live = false
    }
  }, [code, lang])
  return (
    <>
      <Bar label={lang} code={code} copyTitle="Copy code" />
      <pre>
        {html !== null ? (
          // highlight.js escapes the code: its output is the code's own text in spans.
          <code className="hljs" data-lang={lang || undefined} dangerouslySetInnerHTML={{ __html: html }} />
        ) : (
          <code data-lang={lang || undefined}>{code}</code>
        )}
      </pre>
    </>
  )
}

/** A Mermaid diagram, drawn; its source on request or when it cannot be drawn. */
export function MermaidView({ code }: { code: string }) {
  const baseId = `mmd${useId().replace(/[^a-zA-Z0-9]/g, '')}`
  const seqRef = useRef(0)
  const [svg, setSvg] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [showCode, setShowCode] = useState(false)
  useEffect(() => {
    let live = true
    const renderId = `${baseId}_${++seqRef.current}`
    setSvg(null)
    setError(null)
    const sanitized = stripMermaidDirectives(code)
    loadMermaid()
      .then((mermaid) => mermaid.render(renderId, sanitized))
      .then(({ svg: drawn }) => {
        if (live) setSvg(drawn)
      })
      .catch((e: unknown) => {
        if (live) setError(e instanceof Error ? e.message : String(e))
        // Mermaid leaves its failed drawing in the page.
        document.getElementById(`d${renderId}`)?.remove()
      })
    return () => {
      live = false
    }
  }, [code, baseId])
  const drawn = svg !== null && !showCode
  return (
    <>
      <Bar label="diagram" code={code}>
        {svg !== null && (
          <button type="button" className="md-copy" onClick={() => setShowCode((s) => !s)}>
            {showCode ? 'Show diagram' : 'Show code'}
          </button>
        )}
      </Bar>
      {drawn ? (
        // Mermaid's strict mode sanitizes the drawing it returns.
        <div className="md-diagram" data-testid="md-mermaid" dangerouslySetInnerHTML={{ __html: svg }} />
      ) : (
        <>
          {error && (
            <p className="md-diagram-error small muted" role="status">
              Could not draw this diagram: {error.split('\n')[0]}
            </p>
          )}
          {svg === null && !error && <p className="md-diagram-error small muted">Drawing the diagram…</p>}
          <pre>
            <code data-lang="mermaid">{code}</code>
          </pre>
        </>
      )}
    </>
  )
}

/** SVG markup, drawn as an image: no script runs and nothing is fetched. */
export function SvgView({ code }: { code: string }) {
  const [showCode, setShowCode] = useState(false)
  return (
    <>
      <Bar label="svg" code={code}>
        <button type="button" className="md-copy" onClick={() => setShowCode((s) => !s)}>
          {showCode ? 'Show drawing' : 'Show code'}
        </button>
      </Bar>
      {showCode ? (
        <pre>
          <code data-lang="svg">{code}</code>
        </pre>
      ) : (
        <div className="md-diagram">
          <img alt="Drawing" data-testid="md-svg" src={`data:image/svg+xml;charset=utf-8,${encodeURIComponent(code)}`} />
        </div>
      )}
    </>
  )
}

/** TeX math, typeset; its source until KaTeX has loaded. */
export function MathView({ tex, display }: { tex: string; display: boolean }) {
  const [html, setHtml] = useState<string | null>(null)
  useEffect(() => {
    setHtml(null)
    let live = true
    loadKatex()
      .then((katex) => {
        if (!live) return
        setHtml(
          katex.renderToString(tex, {
            displayMode: display,
            throwOnError: false,
            trust: false,
            strict: 'ignore',
            maxSize: 50,
            maxExpand: 1000,
          }),
        )
      })
      .catch(() => {
        // The source stays.
      })
    return () => {
      live = false
    }
  }, [tex, display])
  const Tag = display ? 'div' : 'span'
  if (html === null)
    return <Tag className={display ? 'md-math md-math--display' : 'md-math'}>{display ? tex : <code>{tex}</code>}</Tag>
  // KaTeX without `trust` writes only its own typesetting markup.
  return (
    <Tag
      className={display ? 'md-math md-math--display' : 'md-math'}
      data-testid="md-math"
      dangerouslySetInnerHTML={{ __html: html }}
    />
  )
}
