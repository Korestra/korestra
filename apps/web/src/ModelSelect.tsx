// SPDX-License-Identifier: Apache-2.0
import { useEffect, useRef, useState } from 'react'
import { modelMeta, modelName, type ModelInfoView } from './models'

// One model picker for the chat, Project settings, Organization → Model
// and a custom agent:
// type to find one among hundreds, each with its name, window,
// the most it writes and its price; the id only here, small, to tell two
// alike apart.

interface Option {
  id: string
  name: string
  meta: string
}

export default function ModelSelect({
  models,
  value,
  onChange,
  empty,
  allowCustom = false,
  disabled = false,
  label = 'Model',
  className = 'input model-select-button',
  title,
  upward = false,
  loading = false,
}: {
  models: ModelInfoView[]
  /** The chosen id; '' is the empty choice. */
  value: string
  onChange: (id: string) => void
  /** The choice that sets nothing (the default), when there is one; `button`
   *  is what the closed picker says for it. */
  empty?: { name: string; meta?: string; button?: string }
  /** A model the list does not have may be typed (a list that could not be read). */
  allowCustom?: boolean
  disabled?: boolean
  /** The button's accessible name. */
  label?: string
  className?: string
  title?: string
  /** Open above the button (the chat's composer is at the bottom). */
  upward?: boolean
  /** The provider's list is still being read: a chosen model is not said
   *  to be missing from it yet. */
  loading?: boolean
}) {
  const [open, setOpen] = useState(false)
  const [query, setQuery] = useState('')
  const [active, setActive] = useState(0)
  const box = useRef<HTMLDivElement>(null)
  useEffect(() => {
    if (!open) return
    const away = (e: MouseEvent) => {
      if (box.current && !box.current.contains(e.target as Node)) setOpen(false)
    }
    document.addEventListener('mousedown', away)
    return () => document.removeEventListener('mousedown', away)
  }, [open])
  const options: Option[] = [
    ...(empty ? [{ id: '', name: empty.name, meta: empty.meta ?? '' }] : []),
    ...models
      .map((m) => ({ id: m.id, name: modelName(m.id, m.label), meta: modelMeta(m) }))
      .sort((a, b) => a.name.localeCompare(b.name)),
  ]
  const words = query.toLowerCase().split(/\s+/).filter(Boolean)
  const shown = options.filter((o) => words.every((w) => `${o.name} ${o.id}`.toLowerCase().includes(w)))
  const typed = query.trim()
  const offerTyped = allowCustom && typed !== '' && !options.some((o) => o.id === typed)
  const current = value ? options.find((o) => o.id === value) : undefined
  const choose = (id: string) => {
    onChange(id)
    setOpen(false)
    setQuery('')
  }
  const shownName = current
    ? current.name
    : value
      ? loading
        ? modelName(value)
        : `${modelName(value)} (not on the provider's list)`
      : (empty?.button ?? empty?.name ?? 'Choose a model')
  return (
    <div className={`model-picker${upward ? '' : ' model-picker--down'}`} ref={box}>
      <button
        type="button"
        className={className}
        aria-label={label}
        aria-haspopup="listbox"
        aria-expanded={open}
        data-value={value}
        disabled={disabled}
        title={title}
        onClick={() => {
          setOpen((o) => !o)
          setActive(0)
        }}
      >
        <span className="model-select-name">{shownName}</span>
        {current?.meta && !upward && <span className="model-select-meta">{current.meta}</span>}
      </button>
      {open && (
        <div className="model-popover">
          <input
            autoFocus
            className="input"
            aria-label="Search models"
            placeholder={allowCustom ? 'Search models, or type a model id…' : 'Search models…'}
            value={query}
            onChange={(e) => {
              setQuery(e.target.value)
              setActive(0)
            }}
            onKeyDown={(e) => {
              if (e.key === 'ArrowDown') {
                e.preventDefault()
                setActive((a) => Math.min(a + 1, shown.length - 1))
              } else if (e.key === 'ArrowUp') {
                e.preventDefault()
                setActive((a) => Math.max(a - 1, 0))
              } else if (e.key === 'Enter') {
                e.preventDefault()
                if (shown[active]) choose(shown[active].id)
                else if (offerTyped) choose(typed)
              } else if (e.key === 'Escape') {
                setOpen(false)
              }
            }}
          />
          <ul role="listbox" aria-label="Models">
            {shown.slice(0, 300).map((o, i) => (
              <li
                key={o.id || 'default'}
                role="option"
                aria-selected={o.id === value}
                className={i === active ? 'active' : undefined}
                onMouseEnter={() => setActive(i)}
                onMouseDown={(e) => {
                  e.preventDefault()
                  choose(o.id)
                }}
              >
                <span className="model-name">{o.name}</span>
                {o.meta && <span className="model-meta">{o.meta}</span>}
                {o.id && o.id !== o.name && <span className="model-id">{o.id}</span>}
              </li>
            ))}
            {offerTyped && (
              <li
                role="option"
                aria-selected={false}
                onMouseDown={(e) => {
                  e.preventDefault()
                  choose(typed)
                }}
              >
                <span className="model-name">Use “{typed}”</span>
                <span className="model-meta">A model id the list does not show</span>
              </li>
            )}
          </ul>
          {shown.length === 0 && !offerTyped && <p className="chat-faint small">No model matches “{query}”.</p>}
        </div>
      )}
    </div>
  )
}
