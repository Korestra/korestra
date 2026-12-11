// SPDX-License-Identifier: Apache-2.0
import { useEffect, useRef, useState, type ReactNode } from 'react'
import { createRoot } from 'react-dom/client'

/**
 * Small pieces every page shares, so the same thing looks and behaves the
 * same everywhere: the confirmation dialog (instead of the browser's own
 * `window.confirm`), tabs, and a pager for long lists inside a card.
 */

export interface ConfirmOptions {
  title: string
  /** What happens, in a sentence or two; paragraphs on blank lines. */
  body?: ReactNode
  /** The button that goes ahead: "Delete", "Rebuild memory"… */
  confirm: string
  cancel?: string
  /** Red button: it cannot be undone. */
  danger?: boolean
}

function ConfirmDialog({ options, onDone }: { options: ConfirmOptions; onDone: (yes: boolean) => void }) {
  const cancel = useRef<HTMLButtonElement>(null)
  useEffect(() => {
    // The safe choice has the focus; Escape cancels.
    cancel.current?.focus()
    const key = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onDone(false)
    }
    window.addEventListener('keydown', key)
    return () => window.removeEventListener('keydown', key)
  }, [onDone])
  return (
    <div className="modal-backdrop" onClick={() => onDone(false)}>
      <div
        className="modal"
        role="alertdialog"
        aria-modal="true"
        aria-labelledby="korestra-confirm-title"
        onClick={(e) => e.stopPropagation()}
        data-testid="confirm-dialog"
      >
        <h3 id="korestra-confirm-title" className="modal-title">
          {options.title}
        </h3>
        {options.body && <div className="modal-body">{options.body}</div>}
        <div className="modal-actions">
          <button ref={cancel} type="button" className="btn btn-ghost" onClick={() => onDone(false)}>
            {options.cancel ?? 'Cancel'}
          </button>
          <button
            type="button"
            className={`btn ${options.danger ? 'btn-danger-solid' : 'btn-primary'}`}
            onClick={() => onDone(true)}
          >
            {options.confirm}
          </button>
        </div>
      </div>
    </div>
  )
}

/** Ask before something that is hard to undo. Resolves `true` to go ahead. */
export function confirmDialog(options: ConfirmOptions): Promise<boolean> {
  return new Promise((resolve) => {
    const host = document.createElement('div')
    document.body.appendChild(host)
    const root = createRoot(host)
    const done = (yes: boolean) => {
      root.unmount()
      host.remove()
      resolve(yes)
    }
    root.render(<ConfirmDialog options={options} onDone={done} />)
  })
}

/** One tab style for every page. */
export function Tabs<T extends string>({
  tabs,
  current,
  onChange,
  label,
}: {
  tabs: Array<{ id: T; label: ReactNode }>
  current: T
  onChange: (id: T) => void
  label: string
}) {
  return (
    <div className="tabs" role="tablist" aria-label={label}>
      {tabs.map((t) => (
        <button
          key={t.id}
          type="button"
          role="tab"
          className="tab"
          aria-selected={current === t.id}
          onClick={() => onChange(t.id)}
        >
          {t.label}
        </button>
      ))}
    </div>
  )
}

/** A long list shown a page at a time inside its card. */
export function usePaged<T>(items: T[], size = 5) {
  const [page, setPage] = useState(0)
  const pages = Math.max(1, Math.ceil(items.length / size))
  const at = Math.min(page, pages - 1)
  useEffect(() => {
    if (page > pages - 1) setPage(pages - 1)
  }, [page, pages])
  return {
    shown: items.slice(at * size, at * size + size),
    pager: <Pager page={at} pages={pages} total={items.length} size={size} onPage={setPage} />,
  }
}

function Pager({
  page,
  pages,
  total,
  size,
  onPage,
}: {
  page: number
  pages: number
  total: number
  size: number
  onPage: (p: number) => void
}) {
  if (pages <= 1) return null
  const from = page * size + 1
  const to = Math.min(total, from + size - 1)
  return (
    <div className="pager" role="navigation" aria-label="Pages">
      <button type="button" className="btn btn-ghost btn-sm" disabled={page === 0} onClick={() => onPage(page - 1)}>
        ← Previous
      </button>
      <span className="muted small">
        {from}–{to} of {total}
      </span>
      <button
        type="button"
        className="btn btn-ghost btn-sm"
        disabled={page >= pages - 1}
        onClick={() => onPage(page + 1)}
      >
        Next →
      </button>
    </div>
  )
}

/** Text with `inline code` shown as code (server notes write commands so). */
export function InlineCode({ text }: { text: string }) {
  const parts = text.split('`')
  return (
    <>
      {parts.map((p, i) => (i % 2 === 1 ? <code key={i}>{p}</code> : <span key={i}>{p}</span>))}
    </>
  )
}

/**
 * Attributes for an input holding a secret (an API key, a token, a variable
 * value). Browsers ignore `autocomplete="off"` for password fields and fill
 * the person's saved Korestra password in — which saving then stores as the key
 * and sends to a model endpoint (shared-mode e2e).
 * `new-password` keeps saved passwords out; the others ask password
 * managers to stay out too.
 */
export const SECRET_FIELD = {
  autoComplete: 'new-password',
  'data-1p-ignore': 'true',
  'data-lpignore': 'true',
  'data-bwignore': 'true',
} as const

/** `SECRET_FIELD` when `secret`, else no autofill. */
export function secretField(secret: boolean | undefined) {
  return secret ? SECRET_FIELD : ({ autoComplete: 'off' } as const)
}
