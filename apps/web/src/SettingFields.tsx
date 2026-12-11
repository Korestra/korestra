// SPDX-License-Identifier: Apache-2.0
import { Fragment, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import ModelSelect from './ModelSelect'
import { modelName, type ModelInfoView } from './models'
import { apiFetch, problemOf } from './session'
import { secretField } from './ui'
import { choiceOffered, settingRowsOf, text } from './registry'

// The fields of the model and agent settings, shared by Project settings and
// Organization → Model: the
// model is chosen provider first, only that provider's fields follow, and
// everything a person rarely changes is under a folded Advanced. A setting
// the layout does not name lands in Advanced, so none is ever hidden.

interface Kind {
  type: 'text' | 'url' | 'number' | 'choice' | 'switch'
  min?: number
  max?: number
  choices?: string[]
}

export interface ProjectSetting {
  name: string
  scope: string
  secret: boolean
  kind: Kind
  group: string
  label: string
  help: string
  set: boolean
  value: string | null
  problem?: string
}

/** What the project's model is now (`GET …/settings` → `effective`). */
export interface Effective {
  configured: boolean
  from: 'project' | 'organization' | 'none'
  provider?: string
  model?: string
  chat_model?: string | null
  problem?: string
}

export type Edits = Record<string, string | null>

export function SettingInput({
  s,
  value,
  editable,
  local,
  provided,
  choices,
  onChange,
}: {
  s: ProjectSetting
  value: string | undefined
  editable: boolean
  local: boolean
  /** What applies when nothing is set, as the provider's list says it. */
  provided?: string
  /** The choices that mean something here (a model's efforts). */
  choices?: string[]
  onChange: (v: string) => void
}) {
  const shown = value ?? (s.secret ? '' : (s.value ?? ''))
  // What applies when nothing is set: what the provider says, else the
  // default.
  const fallback = provided ? provided : s.secret ? 'not set' : 'not set — default'
  if (s.kind.type === 'switch' || s.kind.type === 'choice') {
    const options = (s.kind.type === 'switch' ? ['on', 'off'] : [...(choices ?? s.kind.choices ?? [])]).filter((o) =>
      choiceOffered(s.name, o, local),
    )
    // A stored value the model does not list stays choosable (to change it).
    if (shown && !options.includes(shown)) options.push(shown)
    return (
      <select
        className="input"
        aria-label={s.label}
        disabled={!editable}
        value={shown}
        onChange={(e) => onChange(e.target.value)}
      >
        <option value="">({fallback})</option>
        {options.map((o) => (
          <option key={o} value={o}>
            {o}
          </option>
        ))}
      </select>
    )
  }
  return (
    <input
      className="input"
      aria-label={s.label}
      disabled={!editable}
      type={s.secret ? 'password' : s.kind.type === 'number' ? 'number' : 'text'}
      {...secretField(s.secret)}
      min={s.kind.min}
      max={s.kind.max}
      placeholder={s.secret && s.set ? 'saved — type to replace' : fallback}
      value={shown}
      onChange={(e) => onChange(e.target.value)}
    />
  )
}

/** One setting: its label, field, what removing it means, help and problem. */
export function SettingRow({
  s,
  edits,
  setEdits,
  editable,
  local,
  provided,
  choices,
}: {
  s: ProjectSetting
  edits: Edits
  setEdits: (e: Edits) => void
  editable: boolean
  local: boolean
  provided?: string
  choices?: string[]
}) {
  return (
    <div className="field" data-testid={`setting-${s.name}`}>
      <span className="label" title={s.name}>
        {s.label}
        {s.set && edits[s.name] !== null && local && <span className="pill ok">this project</span>}
        {edits[s.name] === null && <span className="pill warn">removed on save</span>}
      </span>
      <div className="row">
        <SettingInput
          s={s}
          local={local}
          editable={editable}
          provided={provided}
          choices={choices}
          value={edits[s.name] === null ? '' : (edits[s.name] ?? undefined)}
          onChange={(v) => {
            const next = { ...edits }
            // An emptied secret keeps what is stored; an emptied plain value
            // goes back to the default.
            if (v === '' && s.secret) delete next[s.name]
            else if (v === '' && s.set) next[s.name] = null
            else if (v === '' || v === (s.secret ? null : s.value)) delete next[s.name]
            else next[s.name] = v
            setEdits(next)
          }}
        />
        {editable && s.set && edits[s.name] !== null && (s.secret || local) && (
          <button type="button" className="btn btn-ghost btn-sm" onClick={() => setEdits({ ...edits, [s.name]: null })}>
            Remove
          </button>
        )}
      </div>
      {s.help && <span className="hint">{s.help}</span>}
      {s.problem && <span className="alert">{s.problem}</span>}
    </div>
  )
}

/** Rows for `names` (in that order) that the catalog has. */
function Rows({
  names,
  byName,
  ...row
}: {
  names: string[]
  byName: Record<string, ProjectSetting>
  edits: Edits
  setEdits: (e: Edits) => void
  editable: boolean
  local: boolean
  provided?: Record<string, string>
  choices?: Record<string, string[]>
}) {
  return (
    <>
      {names
        .filter((n) => byName[n])
        .map((n) => (
          <SettingRow
            key={n}
            s={byName[n]}
            edits={row.edits}
            setEdits={row.setEdits}
            editable={row.editable}
            local={row.local}
            provided={row.provided?.[n]}
            choices={row.choices?.[n]}
          />
        ))}
    </>
  )
}

/** A folded group of rows. */
function Advanced({ title, children, count }: { title: string; children: React.ReactNode; count: number }) {
  if (count === 0) return null
  return (
    <details className="settings-advanced" data-testid="settings-advanced">
      <summary>
        {title} <span className="faint small">({count})</span>
      </summary>
      <div className="stack">{children}</div>
    </details>
  )
}

// ---- the model -------------------------------------------------------------

/** Where the model comes from; a provider another package adds is a source of its own. */
type Source = 'organization' | 'none' | 'openai' | 'bedrock' | 'local' | (string & {})

/** Where the endpoint and key are; the rest of the model a project may set. */
const ENDPOINT_NAMES = [
  'LLM_PROVIDER',
  'LLM_CHAT_PROVIDER',
  'LLM_BASE_URL',
  'LLM_API_KEY',
  'AWS_BEARER_TOKEN_BEDROCK',
  'AWS_REGION',
  'BEDROCK_REGION',
  'AWS_DEFAULT_REGION',
  'BEDROCK_ENDPOINT',
  'BEDROCK_CONTROL_ENDPOINT',
  'BEDROCK_MANTLE_ENDPOINT',
]
const LOCAL_ENDPOINT = ['KORESTRA_LOCAL_MODEL_URL', 'KORESTRA_LOCAL_MODEL_ID', 'KORESTRA_LOCAL_MODEL_NAME', 'KORESTRA_LOCAL_MODEL_KEY']
/** The fields of each source; a provider another package adds has none here. */
const SOURCE_FIELDS: Record<string, string[]> = {
  openai: ['LLM_BASE_URL', 'LLM_API_KEY'],
  bedrock: ['AWS_BEARER_TOKEN_BEDROCK', 'AWS_REGION'],
  local: LOCAL_ENDPOINT,
}
/** Only meaningful on Bedrock: shown (under Advanced) only there. */
const BEDROCK_ONLY = [
  'BEDROCK_REGION',
  'AWS_DEFAULT_REGION',
  'BEDROCK_ENDPOINT',
  'BEDROCK_CONTROL_ENDPOINT',
  'BEDROCK_MANTLE_ENDPOINT',
  'BEDROCK_WEB_SEARCH_EXTERNAL',
]
const MODEL_MAIN = ['LLM_MODEL', 'LLM_REASONING_EFFORT']
const MODEL_CHAT = ['LLM_CHAT_MODEL', 'LLM_CHAT_REASONING_EFFORT', 'LLM_CHAT_MODELS']
const MODEL_GROUPS = ['Model', 'Model prices']

/** Words for each source; another package words its own sources, or these, with `source.<id>` and `source.<id>.help`. */
const SOURCE_TEXT: Partial<Record<Source, [string, string]>> = {
  organization: ['The organization’s model', 'Set on Organization → Model; used when the project names no model of its own.'],
  none: ['No organization model', 'Each project sets its own.'],
  openai: [
    'An OpenAI-compatible endpoint',
    'OpenAI, a gateway (OpenRouter, LiteLLM…) or any /v1 API: a base URL and a key.',
  ],
  bedrock: ['Amazon Bedrock', 'A Bedrock API key and its region.'],
  local: ['A local endpoint', 'Ollama, vLLM, LM Studio…: prompts never go to a cloud endpoint.'],
}

/** A provider another package adds is named with `provider.<id>`. */
const PROVIDER_NAMES: Record<string, string> = {
  openai: 'OpenAI-compatible',
  bedrock: 'Amazon Bedrock',
}

function storedOrEdited(byName: Record<string, ProjectSetting>, edits: Edits, name: string): string | null {
  if (name in edits) return edits[name]
  const s = byName[name]
  return s?.set ? (s.value ?? '•') : null
}

/** The providers of `LLM_PROVIDER` beyond the two built in: another package's. */
function addedProviders(byName: Record<string, ProjectSetting>): string[] {
  return (byName.LLM_PROVIDER?.kind.choices ?? []).filter((c) => c !== 'openai' && c !== 'bedrock')
}

/** The source the stored values (and pending edits) say. */
function derive(byName: Record<string, ProjectSetting>, edits: Edits, fallback: Source): Source {
  const v = (n: string) => storedOrEdited(byName, edits, n)
  if (v('KORESTRA_LOCAL_MODEL_URL')) return 'local'
  const provider = v('LLM_PROVIDER')
  if (provider === 'bedrock' || provider === 'openai') return provider
  if (provider && addedProviders(byName).includes(provider)) return provider
  if (v('AWS_BEARER_TOKEN_BEDROCK')) return 'bedrock'
  if (v('LLM_BASE_URL') || v('LLM_API_KEY')) return 'openai'
  return fallback
}

/** `POST …/model/test` (a project's) or `/api/v1/org/model/test`: the
 *  provider's list. */
interface ModelList {
  ok: boolean
  provider: string
  model: string
  model_label?: string
  model_listed?: boolean
  models: ModelInfoView[]
  problem?: string
}

/** A model setting, picked from the provider's list by name. */
function ModelRow({
  s,
  edits,
  setEdits,
  editable,
  local,
  models,
  loading = false,
  empty,
}: {
  s: ProjectSetting
  edits: Edits
  setEdits: (e: Edits) => void
  editable: boolean
  local: boolean
  models: ModelInfoView[]
  /** The provider's list is still being read. */
  loading?: boolean
  /** What applies when it is not set. */
  empty: string
}) {
  const stored = s.set ? (s.value ?? '') : ''
  const value = s.name in edits ? (edits[s.name] ?? '') : stored
  return (
    <div className="field" data-testid={`setting-${s.name}`}>
      <span className="label">
        {s.label}
        {s.set && edits[s.name] !== null && local && <span className="pill ok">this project</span>}
        {edits[s.name] === null && <span className="pill warn">removed on save</span>}
      </span>
      <ModelSelect
        models={models}
        loading={loading}
        value={value}
        allowCustom
        disabled={!editable}
        label={s.label}
        empty={{ name: empty }}
        onChange={(id) => {
          const next = { ...edits }
          if (id === stored) delete next[s.name]
          else if (id === '') {
            if (s.set) next[s.name] = null
            else delete next[s.name]
          } else next[s.name] = id
          setEdits(next)
        }}
      />
      {s.help && <span className="hint">{s.help}</span>}
      {s.problem && <span className="alert">{s.problem}</span>}
    </div>
  )
}

/** `LLM_CHAT_MODELS`: the models the chat screen may offer, by name. */
function OfferedModels({
  s,
  edits,
  setEdits,
  editable,
  models,
}: {
  s: ProjectSetting
  edits: Edits
  setEdits: (e: Edits) => void
  editable: boolean
  models: ModelInfoView[]
}) {
  const stored = s.set ? (s.value ?? '') : ''
  const value = s.name in edits ? (edits[s.name] ?? '') : stored
  const ids = value
    .split(',')
    .map((v) => v.trim())
    .filter(Boolean)
  const save = (next: string[]) => {
    const text = next.join(',')
    const out = { ...edits }
    if (text === stored) delete out[s.name]
    else if (text === '') {
      if (s.set) out[s.name] = null
      else delete out[s.name]
    } else out[s.name] = text
    setEdits(out)
  }
  const named = (id: string) => modelName(id, models.find((m) => m.id === id)?.label)
  return (
    <div className="field" data-testid={`setting-${s.name}`}>
      <span className="label">{s.label}</span>
      <div className="model-chips">
        {ids.length === 0 && <span className="hint">Every model the provider lists.</span>}
        {ids.map((id) => (
          <span key={id} className="pill" title={id}>
            {named(id)}
            {editable && (
              <button
                type="button"
                className="pill-remove"
                aria-label={`Stop offering ${named(id)}`}
                onClick={() => save(ids.filter((x) => x !== id))}
              >
                ×
              </button>
            )}
          </span>
        ))}
      </div>
      {editable && (
        <ModelSelect
          models={models.filter((m) => !ids.includes(m.id))}
          value=""
          allowCustom
          label="Offer another model"
          empty={{ name: 'Offer another model…' }}
          onChange={(id) => {
            if (id) save([...ids, id])
          }}
        />
      )}
      <span className="hint">Only these are offered on the chat screen; none chosen offers every listed model.</span>
    </div>
  )
}

/** What is in use now, in one line. */
export function InUse({
  effective,
  local,
  name,
}: {
  effective: Effective
  local: boolean
  /** The model's name by id, from the provider's list. */
  name: (id: string) => string
}) {
  const from = effective.from === 'organization' ? 'the organization' : local ? 'its Settings' : 'this project'
  return (
    <p className={`callout ${effective.configured ? 'info' : 'warn'}`} data-testid="model-in-use" role="status">
      <span>
        {effective.configured ? (
          <>
            In use now: <strong>{effective.model ? name(effective.model) : 'the provider’s first model'}</strong>
            {effective.provider ? ` on ${PROVIDER_NAMES[effective.provider] ?? text(`provider.${effective.provider}`, effective.provider)}` : ''}
            {effective.chat_model && effective.chat_model !== effective.model
              ? ` · chat: ${name(effective.chat_model)}`
              : ''}{' '}
            — from {from}.
          </>
        ) : (
          <>
            No model is in use for this project yet.
            {effective.problem ? ` ${effective.problem}` : ''} Choose where it comes from below.
          </>
        )}
      </span>
    </p>
  )
}

export function ModelFields({
  settings,
  edits,
  setEdits,
  editable,
  local,
  scope,
  project,
  dirty,
  effective,
  canList = true,
}: {
  settings: ProjectSetting[]
  edits: Edits
  setEdits: (e: Edits) => void
  editable: boolean
  local: boolean
  scope: 'project' | 'organization'
  /** The project whose model is listed (`POST …/model/test`). */
  project?: string
  /** Unsaved changes: the list is of what is saved. */
  dirty: boolean
  /** What is in use now (a project's). */
  effective?: Effective
  /** A saved model to list (the organization's: when it has one). */
  canList?: boolean
}) {
  const byName = Object.fromEntries(settings.map((s) => [s.name, s])) as Record<string, ProjectSetting>
  // Without sign-in a project's model is its own: a provider is chosen.
  const fallback: Source = scope === 'organization' ? 'none' : local ? 'openai' : 'organization'
  const [chosen, setChosen] = useState<Source | null>(null)
  const [localTest, setLocalTest] = useState<string | null>(null)
  const source = chosen ?? derive(byName, edits, fallback)
  // The provider's list, read as soon as there is a saved model to list.
  const listUrl =
    scope === 'organization' ? '/api/v1/org/model/test' : project ? `/api/v1/projects/${project}/model/test` : null
  const listed = useQuery({
    queryKey: ['model-list', listUrl],
    queryFn: async (): Promise<ModelList> => {
      const res = await apiFetch(listUrl!, { method: 'POST', body: '{}' })
      if (!res.ok) throw new Error(await problemOf(res))
      return res.json()
    },
    // A saved endpoint with no model yet is listed too: the list is what a
    // model is chosen from.
    enabled:
      !!listUrl &&
      canList &&
      (scope === 'organization' ||
        effective?.configured !== false ||
        ['LLM_BASE_URL', 'AWS_BEARER_TOKEN_BEDROCK'].some((n) => byName[n]?.set)),
    retry: false,
    staleTime: 5 * 60_000,
  })
  const models = listed.data?.ok ? listed.data.models : []
  const info = (id: string | null | undefined) => (id ? models.find((m) => m.id === id) : undefined)
  const name = (id: string) =>
    modelName(id, info(id)?.label ?? (id === listed.data?.model ? listed.data?.model_label : null))

  const added = addedProviders(byName).filter((o) => choiceOffered('LLM_PROVIDER', o, local))
  const offered: Source[] = (
    scope === 'organization'
      ? (['none', 'openai', 'bedrock'] as Source[])
      : local
        ? (['openai', 'bedrock', 'local', ...added] as Source[])
        : (['organization', 'openai', 'bedrock', 'local', ...added] as Source[])
  ).filter((o) => {
    if (o === 'local') return !!byName.KORESTRA_LOCAL_MODEL_URL
    if (o === 'openai' || o === 'bedrock') return !!byName.LLM_PROVIDER || SOURCE_FIELDS[o].some((n) => byName[n])
    return true
  })

  /** Names the project stores that `pick` would remove. */
  const clearing = (names: string[], from: Edits) => {
    const next = { ...from }
    for (const n of names) {
      if (!byName[n]) continue
      if (byName[n].set) next[n] = null
      else delete next[n]
    }
    return next
  }
  const pick = (to: Source) => {
    setChosen(to)
    if (to === 'organization' || to === 'none') {
      setEdits(clearing([...ENDPOINT_NAMES, ...LOCAL_ENDPOINT], edits))
      return
    }
    if (to === 'local') return
    // A provider: say it, and drop a local endpoint (it would win).
    const next = clearing(LOCAL_ENDPOINT, edits)
    if (byName.LLM_PROVIDER) {
      if (byName.LLM_PROVIDER.set && byName.LLM_PROVIDER.value === to) delete next.LLM_PROVIDER
      else next.LLM_PROVIDER = to
    }
    setEdits(next)
  }
  const removesOwn =
    (source === 'organization' || source === 'none') &&
    [...ENDPOINT_NAMES, ...LOCAL_ENDPOINT].some((n) => edits[n] === null)

  // The model each role uses now: what is (being) set, else what is in use.
  const value = (n: string) => {
    const v = storedOrEdited(byName, edits, n)
    return v && v !== '•' ? v : null
  }
  const agentModel = value('LLM_MODEL') ?? effective?.model ?? null
  const chatModel = value('LLM_CHAT_MODEL') ?? effective?.chat_model ?? agentModel
  const agentInfo = info(agentModel)
  const chatInfo = info(chatModel) ?? agentInfo
  // What the provider says, shown where nothing is set: nothing to type.
  const tokensText = (n?: number | null) => (n ? n.toLocaleString('en-US') : null)
  const priceText = (p?: number | null) =>
    p === null || p === undefined ? null : `$${p < 1 ? p.toFixed(3) : p.toFixed(2)}`
  const providerSays = (v: string | null, what = 'the provider’s') => (v ? `${v} (${what})` : undefined)
  const provided: Record<string, string> = Object.fromEntries(
    Object.entries({
      LLM_CONTEXT_TOKENS: providerSays(tokensText(agentInfo?.context_tokens)),
      LLM_CHAT_CONTEXT_TOKENS: providerSays(tokensText(chatInfo?.context_tokens)),
      LLM_MAX_OUTPUT_TOKENS: providerSays(
        agentInfo?.max_output_tokens ? `up to ${tokensText(agentInfo.max_output_tokens)}` : null,
        'the provider’s maximum',
      ),
      LLM_PRICE_INPUT_PER_MTOK: providerSays(priceText(agentInfo?.prices?.input)),
      LLM_PRICE_OUTPUT_PER_MTOK: providerSays(priceText(agentInfo?.prices?.output)),
      LLM_PRICE_CACHE_READ_PER_MTOK: providerSays(priceText(agentInfo?.prices?.cache_read)),
      LLM_PRICE_CACHE_WRITE_PER_MTOK: providerSays(priceText(agentInfo?.prices?.cache_write)),
      LLM_CHAT_PRICE_INPUT_PER_MTOK: providerSays(priceText(chatInfo?.prices?.input)),
      LLM_CHAT_PRICE_OUTPUT_PER_MTOK: providerSays(priceText(chatInfo?.prices?.output)),
      LLM_CHAT_PRICE_CACHE_READ_PER_MTOK: providerSays(priceText(chatInfo?.prices?.cache_read)),
      LLM_CHAT_PRICE_CACHE_WRITE_PER_MTOK: providerSays(priceText(chatInfo?.prices?.cache_write)),
    }).filter(([, v]) => v !== undefined) as Array<[string, string]>,
  )
  // A model's efforts, as its provider lists them.
  const choices: Record<string, string[]> = {}
  if (agentInfo?.efforts?.length) choices.LLM_REASONING_EFFORT = agentInfo.efforts
  if (chatInfo?.efforts?.length) choices.LLM_CHAT_REASONING_EFFORT = chatInfo.efforts
  const noEffort = (n: string, m?: ModelInfoView) =>
    !!m && (m.efforts ?? []).length === 0 && !byName[n]?.set && edits[n] === undefined
  const placed = new Set([
    'LLM_PROVIDER',
    ...settingRowsOf('model.head').flatMap((r) => r.names),
    ...Object.values(SOURCE_FIELDS).flat(),
    ...MODEL_MAIN,
    ...MODEL_CHAT,
    ...settingRowsOf('model').flatMap((r) => r.names),
  ])
  const otherSources = new Set(
    (Object.keys(SOURCE_FIELDS) as Source[]).filter((k) => k !== source).flatMap((k) => SOURCE_FIELDS[k]),
  )
  const advanced = settings.filter(
    (s) =>
      MODEL_GROUPS.includes(s.group) &&
      !placed.has(s.name) &&
      !otherSources.has(s.name) &&
      (source === 'bedrock' || !BEDROCK_ONLY.includes(s.name) || s.set),
  )
  const row = { byName, edits, setEdits, editable, local, provided, choices }
  const pickerRow = { edits, setEdits, editable, local, models, loading: listed.isLoading }

  return (
    <div className="stack model-fields">
      {effective && <InUse effective={effective} local={local} name={name} />}
      {settingRowsOf('model.head').map((r) => (
        <Rows key={r.title} names={r.names.filter((n) => byName[n])} {...row} />
      ))}
      <fieldset className="field model-source" data-testid="model-source" disabled={!editable}>
        <legend className="label">Where the model comes from</legend>
        <div className="choice-cards">
          {offered.map((o) => (
            <label key={o} className={`choice-card${source === o ? ' selected' : ''}`}>
              <input
                type="radio"
                name={`model-source-${scope}`}
                checked={source === o}
                onChange={() => pick(o)}
                aria-describedby={`model-source-${o}-hint`}
              />
              <span>
                <span className="choice-title">{text(`source.${o}`, SOURCE_TEXT[o]?.[0] ?? o)}</span>
                <span className="hint" id={`model-source-${o}-hint`}>
                  {text(`source.${o}.help`, SOURCE_TEXT[o]?.[1] ?? '')}
                </span>
              </span>
            </label>
          ))}
        </div>
      </fieldset>
      {removesOwn && (
        <p className="notice small" data-testid="model-source-note">
          Saving removes this project’s own endpoint and key.
          {source === 'organization' ? text('model-source.organization-note', ' The organization’s model is used.') : ''}
        </p>
      )}
      <Rows names={SOURCE_FIELDS[source] ?? []} {...row} />
      {source === 'local' && project && (
        <div className="row">
          <button
            type="button"
            className="btn btn-sm"
            disabled={dirty}
            title={dirty ? 'Save first: the check reads what is saved' : undefined}
            onClick={async () => {
              setLocalTest(null)
              const res = await apiFetch(`/api/v1/projects/${project}/model/local-test`, { method: 'POST', body: '{}' })
              const data = await res.json().catch(() => ({}))
              setLocalTest(
                res.ok
                  ? `The local endpoint answered. Models: ${(data.models ?? []).join(', ') || 'none listed'}`
                  : (data.detail ?? 'the local endpoint did not answer'),
              )
            }}
          >
            Check the local endpoint
          </button>
          {dirty && (
            <span className="hint small" data-testid="local-test-save-first">
              Save first: the check reads what is saved.
            </span>
          )}
          {localTest && (
            <span className="hint" role="status">
              {localTest}
            </span>
          )}
        </div>
      )}
      {/* No organization model: nothing below means anything. */}
      {source !== 'none' && (
        <>
          <h4 className="settings-subhead">Model</h4>
          {byName.LLM_MODEL && source !== 'local' && (
            <ModelRow s={byName.LLM_MODEL} {...pickerRow} empty="Not set" />
          )}
          {listUrl && source !== 'local' && (
            <div className="row model-list-status">
              {listed.isFetching && <span className="hint small">Reading the provider’s models…</span>}
              {!listed.isFetching && listed.data?.ok && (
                <span className="hint small" data-testid="model-test-result">
                  {listed.data.models.length} models from the provider
                  {listed.data.model_listed === false && listed.data.model
                    ? ` — “${name(listed.data.model)}” is not one of them.`
                    : '.'}
                </span>
              )}
              {dirty && (
                <span className="hint small" data-testid="model-save-first">
                  Save your changes first, then press “Check the connection”: the model list is read with the saved key.
                </span>
              )}
              {!listed.isFetching && listed.data && !listed.data.ok && (
                <span className="alert small" role="alert">
                  {listed.data.problem}
                </span>
              )}
              {!listed.isFetching && listed.isError && (
                <span className="alert small" role="alert">
                  {(listed.error as Error).message}
                </span>
              )}
              <button
                type="button"
                className="btn btn-ghost btn-sm"
                data-testid="model-test"
                disabled={dirty || listed.isFetching}
                title={dirty ? 'Save first: the list is of what is saved' : 'Read the provider’s list again'}
                onClick={() => void listed.refetch()}
              >
                Check the connection
              </button>
            </div>
          )}
          {noEffort('LLM_REASONING_EFFORT', agentInfo) ? (
            <p className="hint small" data-testid="no-effort">
              {name(agentModel ?? '')} has no reasoning effort to choose.
            </p>
          ) : (
            <Rows names={['LLM_REASONING_EFFORT']} {...row} />
          )}
          {MODEL_CHAT.some((n) => byName[n]) && (
            <>
              <h4 className="settings-subhead">Chat</h4>
              {byName.LLM_CHAT_MODEL && (
                <ModelRow
                  s={byName.LLM_CHAT_MODEL}
                  {...pickerRow}
                  empty="Same as the model above"
                />
              )}
              {noEffort('LLM_CHAT_REASONING_EFFORT', chatInfo) ? null : (
                <Rows names={['LLM_CHAT_REASONING_EFFORT']} {...row} />
              )}
              {byName.LLM_CHAT_MODELS && (
                <OfferedModels
                  s={byName.LLM_CHAT_MODELS}
                  edits={edits}
                  setEdits={setEdits}
                  editable={editable}
                  models={models}
                />
              )}
            </>
          )}
          {settingRowsOf('model')
            .filter((r) => r.names.some((n) => byName[n]))
            .map((r) => (
              <Fragment key={r.title}>
                <h4 className="settings-subhead">{r.title}</h4>
                <Rows names={r.names} {...row} />
              </Fragment>
            ))}
          <Advanced title="Advanced: limits, prices and overrides" count={advanced.length}>
            <Rows names={advanced.map((s) => s.name)} {...row} />
          </Advanced>
        </>
      )}
    </div>
  )
}

// ---- the agent -------------------------------------------------------------

/** The choices a project makes; the numbers are under Advanced. */
const AGENT_MAIN = [
  'KORESTRA_AUTO_APPROVE',
  'KORESTRA_WIDE_SEARCH',
  'KORESTRA_WEB_FETCH',
  'KORESTRA_SOURCE_IMAGES',
  'KORESTRA_REMOTE_EGRESS',
  'KORESTRA_CHAT_COMMAND_ALLOW',
]

export function AgentFields({
  settings,
  edits,
  setEdits,
  editable,
  local,
}: {
  settings: ProjectSetting[]
  edits: Edits
  setEdits: (e: Edits) => void
  editable: boolean
  local: boolean
}) {
  const byName = Object.fromEntries(settings.map((s) => [s.name, s])) as Record<string, ProjectSetting>
  const advanced = settings.filter(
    (s) => !MODEL_GROUPS.includes(s.group) && s.group !== 'Search and RAG' && !AGENT_MAIN.includes(s.name),
  )
  const row = { byName, edits, setEdits, editable, local }
  return (
    <div className="stack agent-fields">
      <Rows names={AGENT_MAIN} {...row} />
      <Advanced title="Advanced: steps, compaction, intervals and sizes" count={advanced.length}>
        <Rows names={advanced.map((s) => s.name)} {...row} />
      </Advanced>
    </div>
  )
}
