// SPDX-License-Identifier: Apache-2.0
import { pricePerM } from './cost'

// Models as people read them:
// the provider's name everywhere, the id only where a model is
// picked; what the provider says about each — its window, the most it
// writes, its efforts and prices.

export interface ModelPrices {
  input: number | null
  output: number | null
  cache_read?: number | null
  cache_write?: number | null
}

/** One model of a provider's list, as the API gives it. */
export interface ModelInfoView {
  id: string
  label?: string | null
  context_tokens?: number | null
  max_output_tokens?: number | null
  efforts?: string[]
  prices?: ModelPrices | null
  inputs?: string[]
}

/** An id made readable when no list names it (`x-ai/grok-4.7` → `Grok 4.7`);
 *  the server's `llm::readable_model_id` does the same. */
export function prettyModel(id: string): string {
  const free = id.endsWith(':free')
  let name = (free ? id.slice(0, -5) : id).split('/').pop() ?? id
  for (const region of ['us.', 'eu.', 'apac.', 'global.', 'jp.', 'au.']) {
    if (name.startsWith(region)) name = name.slice(region.length)
  }
  const dot = name.indexOf('.')
  if (dot > 0 && !/\d/.test(name.slice(0, dot)) && dot < name.length - 1) name = name.slice(dot + 1)
  name = name.replace(/-v[\d:]+$/, '')
  const words = name
    .split(/[-_ ]+/)
    .filter((w) => w && !/^\d{8}$/.test(w))
    // A short word with no vowel is an initialism (gpt, vl, glm).
    .map((w) =>
      /^[a-z]{1,3}$/i.test(w) && !/[aeiou]/i.test(w)
        ? w.toUpperCase()
        : /^[a-z]/i.test(w)
          ? w[0].toUpperCase() + w.slice(1)
          : w,
    )
  const out: string[] = []
  for (const w of words) {
    const last = out[out.length - 1]
    if (last && /^\d+$/.test(last) && /^\d{1,2}$/.test(w)) out[out.length - 1] = `${last}.${w}`
    else out.push(w)
  }
  return free ? `${out.join(' ')} (free)` : out.join(' ')
}

/** A model's name: the provider's label, else the id made readable. */
export function modelName(id: string | null | undefined, label?: string | null): string {
  if (label) return label
  return id ? prettyModel(id) : ''
}

/** 1000000 -> "1M tokens", 128000 -> "128K tokens". */
export function contextLabel(tokens: number | null | undefined): string {
  if (!tokens) return ''
  if (tokens >= 1_000_000) return `${+(tokens / 1_000_000).toFixed(1)}M tokens`
  return `${Math.round(tokens / 1000)}K tokens`
}

/** What a model offers, after its name: context, most written, price per million tokens. */
export function modelMeta(m: ModelInfoView): string {
  const ctx = contextLabel(m.context_tokens)
  const out = m.max_output_tokens ? `writes up to ${contextLabel(m.max_output_tokens).replace(' tokens', '')}` : ''
  const p = m.prices
  // Per million tokens, as the provider lists them.
  const price =
    p && p.input !== null && p.output !== null && p.input !== undefined && p.output !== undefined
      ? `${pricePerM(p.input)} in / ${pricePerM(p.output)} out per M`
      : ''
  return [ctx, out, price].filter(Boolean).join(' · ')
}
