// SPDX-License-Identifier: Apache-2.0
import { useEffect, useMemo, useRef, useState } from 'react'
import { setView, type View } from './nav'
import { pageOf } from './registry'
import { selectProject, tint, useProjects } from './ProjectPicker'

/** Ctrl K (⌘ K on a Mac) opens the jump list from anywhere. */
export function usePaletteShortcut(open: () => void) {
  useEffect(() => {
    const on = (e: KeyboardEvent) => {
      if ((e.ctrlKey || e.metaKey) && !e.altKey && e.key.toLowerCase() === 'k') {
        e.preventDefault()
        open()
      }
    }
    window.addEventListener('keydown', on)
    return () => window.removeEventListener('keydown', on)
  }, [open])
}

interface Item {
  key: string
  group: 'Projects' | 'Pages'
  label: string
  sub: string
  go: () => void
  tint?: { background: string; color: string }
  icon?: string
}

/**
 * Jump to a project or a page.
 * Only the pages this person may open are offered.
 */
export default function Palette({ views, onClose }: { views: View[]; onClose: () => void }) {
  const projects = useProjects()
  const [q, setQ] = useState('')
  const [at, setAt] = useState(0)
  const input = useRef<HTMLInputElement>(null)
  useEffect(() => input.current?.focus(), [])

  const items = useMemo(() => {
    const needle = q.trim().toLowerCase()
    const match = (...texts: string[]) => !needle || texts.some((t) => t.toLowerCase().includes(needle))
    const list: Item[] = []
    for (const p of projects.data ?? []) {
      if (!match(p.name)) continue
      list.push({
        key: `p:${p.id}`,
        group: 'Projects',
        label: p.name,
        sub: p.lifecycle === 'archived' ? 'Archived' : '',
        tint: tint(p.name),
        go: () => {
          selectProject(p.id)
          setView('home', `?project=${encodeURIComponent(p.id)}`)
        },
      })
    }
    for (const v of views) {
      const page = pageOf(v)
      if (!page || !match(page.label, page.hint)) continue
      list.push({ key: `v:${v}`, group: 'Pages', label: page.label, sub: page.hint, icon: page.icon, go: () => setView(v) })
    }
    return list
  }, [q, projects.data, views])

  useEffect(() => setAt(0), [q])
  const pick = (item: Item | undefined) => {
    if (!item) return
    onClose()
    item.go()
  }

  return (
    <div className="palette-backdrop" onMouseDown={onClose}>
      <div
        className="palette"
        role="dialog"
        aria-modal="true"
        aria-label="Jump to a project or page"
        onMouseDown={(e) => e.stopPropagation()}
      >
        <div className="palette-search">
          <svg viewBox="0 0 24 24" aria-hidden="true">
            <path d="M11 19a8 8 0 1 0 0-16 8 8 0 0 0 0 16zM21 21l-4.3-4.3" />
          </svg>
          <input
            ref={input}
            role="combobox"
            aria-expanded="true"
            aria-controls="palette-list"
            aria-activedescendant={items[at] ? `palette-${at}` : undefined}
            aria-label="Search projects and pages"
            placeholder="Search projects and pages"
            value={q}
            onChange={(e) => setQ(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'ArrowDown') {
                e.preventDefault()
                setAt((i) => Math.min(items.length - 1, i + 1))
              } else if (e.key === 'ArrowUp') {
                e.preventDefault()
                setAt((i) => Math.max(0, i - 1))
              } else if (e.key === 'Enter') {
                e.preventDefault()
                pick(items[at])
              } else if (e.key === 'Escape') {
                e.preventDefault()
                onClose()
              }
            }}
          />
          <span className="kbd">Esc</span>
        </div>
        <ul id="palette-list" role="listbox" aria-label="Results" className="palette-list">
          {items.length === 0 && <li className="palette-empty">Nothing matches “{q}”.</li>}
          {items.map((item, i) => (
            <li key={item.key} role="presentation">
              {(i === 0 || items[i - 1].group !== item.group) && <p className="palette-group">{item.group}</p>}
              <div
                id={`palette-${i}`}
                role="option"
                aria-selected={i === at}
                className={`palette-item${i === at ? ' on' : ''}`}
                onMouseMove={() => setAt(i)}
                onClick={() => pick(item)}
              >
                {item.tint ? (
                  <span className="avatar square" style={item.tint} aria-hidden="true">
                    {item.label.trim().charAt(0).toUpperCase()}
                  </span>
                ) : (
                  <span className="palette-icon" aria-hidden="true">
                    <svg viewBox="0 0 24 24">
                      <path d={item.icon} />
                    </svg>
                  </span>
                )}
                <span className="palette-label">{item.label}</span>
                {item.sub && <span className="palette-sub">{item.sub}</span>}
              </div>
            </li>
          ))}
        </ul>
      </div>
    </div>
  )
}
