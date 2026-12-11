// SPDX-License-Identifier: Apache-2.0
import { text } from './registry'

const textOrNone = (key: string) => text(key, '') || undefined

/**
 * Tokens and dollars as the page shows them.
 */

export interface TokenUsage {
  calls: number
  input: number
  cache_read: number
  cache_write: number
  output: number
}

/** What one agent run, chat reply or memory rewrite used and cost. */
export interface Spend {
  model: string
  usage: TokenUsage
  cost_usd: number | null
  price_source: 'settings' | 'provider' | 'litellm' | 'unknown' | string
}

/** "$0.0185", "$4.52"; "—" when the price is unknown. */
export function dollars(cost: number | null | undefined): string {
  if (cost === null || cost === undefined) return '—'
  if (cost === 0) return '$0.00'
  if (cost < 0.1) return `$${cost.toFixed(4)}`
  return `$${cost.toFixed(2)}`
}

/** 1234567 → "1.23M", 12345 → "12.3k", 7290 → "7.3k", 950 → "950": one
 *  format in a column (it mixed "38.1k" with "7,290"). */
export function tokens(n: number | null | undefined): string {
  const v = n ?? 0
  if (v >= 1_000_000) return `${(v / 1_000_000).toFixed(2)}M`
  if (v >= 1000) return `${(v / 1000).toFixed(1)}k`
  return String(v)
}

/** A price per million tokens: "$0.10", "$0.075", "$2.50", "$15" — never
 *  "$0.1000" (a per-token price times a million is not round). */
export function pricePerM(price: number | null | undefined): string {
  if (price === null || price === undefined) return '—'
  const rounded = Number(price.toPrecision(4))
  if (rounded === 0) return '$0'
  if (rounded >= 10 && Number.isInteger(rounded)) return `$${rounded}`
  const two = rounded.toFixed(2)
  return Number(two) === rounded ? `$${two}` : `$${String(rounded)}`
}

/** How a reply's cost was worked out, in words; a source another package adds
 *  is worded with [`priceSource`]. */
export const PRICE_SOURCE: Record<string, string> = {
  settings: 'priced from your settings',
  provider: 'priced from the provider’s model list',
  litellm: 'priced from LiteLLM’s public price list',
  unknown: 'no known price',
}

/** "12.3k in (8k cache read, 1k cache write) · 900 out". */
export function tokenLine(u: {
  input: number
  cache_read: number
  cache_write: number
  output: number
}): string {
  const cached = [
    u.cache_read > 0 ? `${tokens(u.cache_read)} cache read` : '',
    u.cache_write > 0 ? `${tokens(u.cache_write)} cache write` : '',
  ].filter(Boolean)
  return `${tokens(u.input)} in${cached.length ? ` (${cached.join(', ')})` : ''} · ${tokens(u.output)} out`
}

/** How a reply's cost was worked out, in words. */
export function priceSource(source: string): string | undefined {
  return PRICE_SOURCE[source] ?? textOrNone(`price.${source}`)
}
