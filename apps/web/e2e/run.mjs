#!/usr/bin/env node
// SPDX-License-Identifier: Apache-2.0
// End-to-end check of the SHIPPED artifacts: the built SPA bundle, the real
// `korestra` binary and a real PostgreSQL cluster, for an installation of one
// project: without sign-in, and as a team of one organization. No mocks, no
// fixtures, no credentials: nothing here reads a real source.
//
// This script fails loudly on the first broken expectation and exits non-zero.
// It never reports success for a step it skipped.
import { spawn, execFileSync } from 'node:child_process'
import { mkdtempSync, rmSync, existsSync, readFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join, resolve, dirname } from 'node:path'
import { fileURLToPath } from 'node:url'
import net from 'node:net'
import http from 'node:http'

const here = dirname(fileURLToPath(import.meta.url))
const webRoot = resolve(here, '..')
// The display name is written once, in src/product.ts.
const PRODUCT = readFileSync(join(webRoot, 'src/product.ts'), 'utf8').match(/PRODUCT = '([^']+)'/)[1]
const srcRoot = resolve(webRoot, '../..')
// The build directory may be shared with other workspaces: ask cargo where it is.
const targetDir =
  process.env.CARGO_TARGET_DIR ??
  JSON.parse(
    execFileSync('cargo', ['metadata', '--no-deps', '--format-version', '1'], {
      cwd: srcRoot,
      encoding: 'utf8',
      maxBuffer: 64 * 1024 * 1024,
    }),
  ).target_directory
// The program under test.
const korestra = join(targetDir, 'debug', 'korestra')
// The built web app under test.
const dist = join(webRoot, 'dist')

// No credentials: the service under test must never reach a real model
// provider, whatever the shell running this exported.
const { LLM_API_KEY, LLM_BASE_URL, LLM_MODEL, LLM_CHAT_MODEL, ...serviceEnv } = process.env
void [LLM_API_KEY, LLM_BASE_URL, LLM_MODEL, LLM_CHAT_MODEL]

const pgBin = ['/usr/lib/postgresql/18/bin', '/usr/lib/postgresql/17/bin'].find((p) =>
  existsSync(join(p, 'initdb')),
)

let passed = 0
const failures = []
function check(desc, ok, detail = '') {
  if (ok) {
    passed++
    console.log(`PASS  ${desc}`)
  } else {
    failures.push(`${desc}${detail ? ` — ${detail}` : ''}`)
    console.log(`FAIL  ${desc}${detail ? ` — ${detail}` : ''}`)
  }
}

function freePort() {
  return new Promise((res, rej) => {
    const s = net.createServer()
    s.listen(0, '127.0.0.1', () => {
      const { port } = s.address()
      s.close(() => res(port))
    })
    s.on('error', rej)
  })
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

// Node's fetch (undici) silently drops an `Origin` header — it is on the
// forbidden-header list — and this service REQUIRES a local Origin on every
// mutation. So requests go through node:http, which sets exactly what we ask.
function request(url, { method = 'GET', headers = {}, body } = {}) {
  const u = new URL(url)
  return new Promise((res, rej) => {
    const req = http.request(
      {
        hostname: u.hostname,
        port: u.port,
        path: u.pathname + u.search,
        method,
        headers: {
          ...(body ? { 'content-type': 'application/json' } : {}),
          ...headers,
        },
      },
      (r) => {
        let data = ''
        r.on('data', (d) => (data += d))
        r.on('end', () =>
          res({
            status: r.statusCode,
            ok: r.statusCode >= 200 && r.statusCode < 300,
            headers: { get: (k) => r.headers[k.toLowerCase()] ?? null },
            text: async () => data,
            json: async () => JSON.parse(data),
          }),
        )
      },
    )
    req.on('error', rej)
    if (body) req.write(body)
    req.end()
  })
}

async function waitFor(fn, attempts = 120, gap = 250) {
  for (let i = 0; i < attempts; i++) {
    try {
      if (await fn()) return true
    } catch {
      /* not up yet */
    }
    await sleep(gap)
  }
  return false
}

if (!pgBin) {
  console.error('e2e: PostgreSQL binaries not found (needs postgresql-17 or -18).')
  process.exit(1)
}
for (const [what, path] of [
  ['korestra binary', korestra],
  ['built SPA (run `npm run build` first)', join(dist, 'index.html')],
]) {
  if (!existsSync(path)) {
    console.error(`e2e: missing ${what}: ${path}`)
    process.exit(1)
  }
}

const work = mkdtempSync(join(tmpdir(), 'korestra-e2e-'))
const children = []
function cleanup() {
  for (const c of children) {
    try {
      c.kill('SIGTERM')
    } catch {
      /* already gone */
    }
  }
  try {
    rmSync(work, { recursive: true, force: true })
  } catch {
    /* best effort */
  }
}
process.on('exit', cleanup)

const pgPort = await freePort()
const pgDir = join(work, 'pg')
execFileSync(join(pgBin, 'initdb'), ['-D', pgDir, '--auth-local=trust', '--auth-host=trust', '-U', 'korestra'], {
  stdio: 'ignore',
})
children.push(
  spawn(join(pgBin, 'postgres'), ['-D', pgDir, '-p', String(pgPort), '-k', '/tmp', '-h', '127.0.0.1'], {
    stdio: 'ignore',
  }),
)
const dbUrl = `postgres://korestra@127.0.0.1:${pgPort}/postgres`
const pgUp = await waitFor(() => {
  execFileSync(join(pgBin, 'psql'), ['-q', dbUrl, '-c', 'SELECT 1'], { stdio: 'ignore' })
  return true
})
if (!pgUp) {
  console.error('e2e: postgres did not start')
  process.exit(1)
}

const webPort = await freePort()
const dataDir = join(work, 'data')
const logPath = join(work, 'serve.log')
const serve = spawn(korestra, ['serve', '--mode', 'local', '--port', String(webPort), '--data-dir', dataDir], {
  // Reference search would reach real tools with whatever credentials the
  // shell holds: off here, exercised by its own tests and drill.
  env: { ...serviceEnv, KORESTRA_DATABASE_URL: dbUrl, KORESTRA_WEB_DIST: dist, KORESTRA_WIDE_SEARCH: 'off' },
  stdio: ['ignore', 'pipe', 'pipe'],
})
children.push(serve)
let serveLog = ''
serve.stdout.on('data', (d) => (serveLog += d))
serve.stderr.on('data', (d) => (serveLog += d))

const base = `http://127.0.0.1:${webPort}`
// The health route sits behind the session guard: any HTTP answer means
// the listener is up, including the 401 an unauthenticated probe gets.
const up = await waitFor(async () => Boolean((await request(`${base}/api/v1/health`)).status))
if (!up) {
  console.error(`e2e: service did not start\n${serveLog}`)
  process.exit(1)
}

// --- the shipped SPA is served, with a cache policy that survives upgrades --
const index = await request(`${base}/`)
const indexHtml = await index.text()
check('the built SPA is served at /', index.ok && indexHtml.includes('<div id="root">'))
check(
  'the entry document is revalidated on every load',
  /no-cache|no-store/.test(index.headers.get('cache-control') ?? ''),
  index.headers.get('cache-control') ?? 'no cache-control',
)
const assetMatch = indexHtml.match(/src="(\/assets\/[^"]+\.js)"/)
check('the entry document references a hashed bundle', Boolean(assetMatch))
if (assetMatch) {
  const asset = await request(base + assetMatch[1])
  check(
    'hashed assets stay cacheable',
    asset.ok && /immutable/.test(asset.headers.get('cache-control') ?? ''),
    asset.headers.get('cache-control') ?? 'no cache-control',
  )
}

// --- session: the printed nonce works once, and nothing else works --------
//
// Order matters: `exchange_nonce` consumes the stored nonce even when the
// presented value is wrong (deliberate: one-use regardless), so a forged
// attempt made FIRST would burn the operator's real link.
const nonce = (serveLog.match(/bootstrap=([0-9a-f]+)/) ?? [])[1]
check('the launcher printed a one-use bootstrap nonce', Boolean(nonce))
const bootstrap = await request(`${base}/api/v1/bootstrap`, {
  method: 'POST',
  headers: { 'content-type': 'application/json', Origin: base },
  body: JSON.stringify({ nonce }),
})
const bootstrapText = await bootstrap.text()
const session = bootstrap.ok ? JSON.parse(bootstrapText).session : null
check(
  'the printed nonce exchanges for a session',
  Boolean(session),
  `status ${bootstrap.status} ${bootstrapText.slice(0, 200)}`,
)

const replay = await request(`${base}/api/v1/bootstrap`, {
  method: 'POST',
  headers: { 'content-type': 'application/json', Origin: base },
  body: JSON.stringify({ nonce }),
})
check('the nonce cannot be replayed', !replay.ok, `status ${replay.status}`)

const forged = await request(`${base}/api/v1/bootstrap`, {
  method: 'POST',
  headers: { 'content-type': 'application/json', Origin: base },
  body: JSON.stringify({ nonce: 'f'.repeat(64) }),
})
check('a forged bootstrap nonce is refused', !forged.ok, `status ${forged.status}`)

const crossOrigin = await request(`${base}/api/v1/bootstrap`, {
  method: 'POST',
  headers: { 'content-type': 'application/json', Origin: 'http://evil.example' },
  body: JSON.stringify({ nonce: 'f'.repeat(64) }),
})
check('a cross-origin mutation is refused', crossOrigin.status === 403, `status ${crossOrigin.status}`)

// --- opening the address is enough
const openSession = await request(`${base}/api/v1/session`, {
  method: 'POST',
  headers: { 'content-type': 'application/json', Origin: base },
  body: '{}',
})
const openSessionText = await openSession.text()
check(
  'a same-origin page gets the session without a launch link',
  openSession.ok && JSON.parse(openSessionText).session === session,
  `status ${openSession.status} ${openSessionText.slice(0, 120)}`,
)
const openedCross = await request(`${base}/api/v1/session`, {
  method: 'POST',
  headers: { 'content-type': 'application/json', Origin: 'http://evil.example' },
  body: '{}',
})
check('another website cannot get the session', openedCross.status === 403, `status ${openedCross.status}`)
const openedRebind = await request(`${base}/api/v1/session`, {
  method: 'POST',
  headers: { 'content-type': 'application/json', Origin: base, Host: 'evil.example' },
  body: '{}',
})
check('a rebound host name cannot get the session', !openedRebind.ok, `status ${openedRebind.status}`)

const api = (path, init = {}) =>
  fetch(base + path, {
    ...init,
    headers: {
      'content-type': 'application/json',
      Origin: base,
      'x-korestra-session': session,
      ...(init.headers ?? {}),
    },
  })

const bodyOf = async (r) => {
  const text = await r.text()
  try {
    return JSON.parse(text)
  } catch {
    return null
  }
}

const unauth = await request(`${base}/api/v1/project`, { headers: { Origin: base } })
check('an unauthenticated API call is refused', unauth.status === 401, `status ${unauth.status}`)

// --- the installation's one project ------------------------------------------
const before = await api('/api/v1/project')
const beforeBody = await bodyOf(before)
check(
  'a clean install has no project until it is set up',
  before.status === 404 && beforeBody?.error === 'not_set_up',
  `status ${before.status} ${JSON.stringify(beforeBody).slice(0, 120)}`,
)

const created = await api('/api/v1/project', {
  method: 'PUT',
  body: JSON.stringify({ name: 'E2E', description: 'End to end.' }),
})
const project = created.ok ? await created.json() : null
check('the project is set up on a clean install', created.status === 201, `status ${created.status}`)
check('the new project reads back as active', project?.lifecycle === 'active', String(project?.lifecycle))

// --- project lifecycle through the real API --------------------------------
const archived = await api(`/api/v1/projects/${project.id}/archive`, {
  method: 'POST',
  body: JSON.stringify({ reason: 'e2e' }),
})
const archiveBody = await archived.json()
check('archiving is server-confirmed', archiveBody.lifecycle === 'archived' && archiveBody.collection_stopped === true)

const badDelete = await api(`/api/v1/projects/${project.id}`, {
  method: 'DELETE',
  body: JSON.stringify({ confirm_slug: 'wrong' }),
})
check('deleting without the exact slug is refused', badDelete.status === 400, `status ${badDelete.status}`)

const deleted = await api(`/api/v1/projects/${project.id}`, {
  method: 'DELETE',
  body: JSON.stringify({ confirm_slug: 'e2e', reason: 'e2e' }),
})
check('deletion is accepted with explicit confirmation', deleted.ok)

const afterDelete = await (await api(`/api/v1/projects/${project.id}`)).json()
check('a deleted project reports the terminal state', afterDelete.lifecycle === 'deleted', String(afterDelete.lifecycle))

const unarchive = await api(`/api/v1/projects/${project.id}/unarchive`, { method: 'POST' })
check('a deleted project can never be unarchived', !unarchive.ok, `status ${unarchive.status}`)

const theProject = await api('/api/v1/project')
check('a deleted project is no longer the installation’s project', theProject.status === 404, `status ${theProject.status}`)

// --- set up again, from a description and links ------------------------------
const linked = await api('/api/v1/project', {
  method: 'PUT',
  body: JSON.stringify({
    name: 'E2E Live',
    description: 'Checks project setup from links.',
    links: ['E2EKEY', 'https://example.com/not-a-source'],
  }),
})
const linkedRefusal = await linked.json()
check(
  `a link ${PRODUCT} cannot collect from is refused with the accepted forms`,
  linked.status === 422 && linkedRefusal.error === 'invalid_link' && String(linkedRefusal.detail).includes('Accepted:'),
  JSON.stringify(linkedRefusal).slice(0, 160),
)
const linkedOk = await api('/api/v1/project', {
  method: 'PUT',
  body: JSON.stringify({ name: 'E2E Live', description: 'Checks project setup from links.', links: ['E2EKEY'] }),
})
const live = await linkedOk.json()
check(
  `the project is set up from a description and links, in its own ${PRODUCT} folder`,
  linkedOk.status === 201 &&
    live.slug === 'e2e-live' &&
    live.links?.[0]?.label === 'Jira project E2EKEY' &&
    String(live.local_path).startsWith(join(dataDir, 'projects')),
  JSON.stringify(live).slice(0, 200),
)
const changed = await api('/api/v1/project', {
  method: 'PUT',
  body: JSON.stringify({ name: 'E2E Live', description: 'Changed.', links: ['E2EKEY'] }),
})
const changedBody = await changed.json()
const reread = await (await api('/api/v1/project')).json()
check(
  'setting it up again changes the same project',
  changed.status === 200 && changedBody.id === live.id && reread.id === live.id && reread.description === 'Changed.' && reread.links?.length === 1,
  `status ${changed.status} ${JSON.stringify(reread).slice(0, 160)}`,
)
const components = await api(`/api/v1/projects/${live.id}/components`)
check('components are gone', components.status === 404, `status ${components.status}`)

// --- delivery surfaces on the live project ----------------------------------
const answer = await (
  await api(`/api/v1/projects/${live.id}/answers`, {
    method: 'POST',
    body: JSON.stringify({ question: 'what does this project use?', limit: 10 }),
  })
).json()
check('ask abstains when nothing is approved', answer.abstained === true, JSON.stringify(answer).slice(0, 120))

// Chat: with nothing approved and nothing collected there is nothing to read,
// so it abstains without inventing a reply — model configured or not.
const chat = await api(`/api/v1/projects/${live.id}/chat`, {
  method: 'POST',
  body: JSON.stringify({ message: 'what does this project use?', history: [] }),
})
const chatBody = await chat.json()
check(
  'chat abstains honestly when there is nothing to answer from',
  chat.ok && chatBody.abstained === true && ['none', 'extractive'].includes(chatBody.mode),
  JSON.stringify(chatBody).slice(0, 160),
)
const emptyChat = await api(`/api/v1/projects/${live.id}/chat`, {
  method: 'POST',
  body: JSON.stringify({ message: '   ' }),
})
check('an empty chat message is refused', emptyChat.status === 400, `status ${emptyChat.status}`)
const secretChat = await api(`/api/v1/projects/${live.id}/chat`, {
  method: 'POST',
  body: JSON.stringify({ message: 'why does ghp_abcdefghijklmnop fail?' }),
})
check(
  'a chat message carrying a credential is refused before it is sent anywhere',
  secretChat.status === 400 && (await secretChat.json()).error === 'message_contains_secret',
  `status ${secretChat.status}`,
)

// Stored chat sessions: create (first turn starts in the background), list,
// open, wait for the reply, delete.
const chats = `/api/v1/projects/${live.id}/chats`
const createdChat = await api(chats, {
  method: 'POST',
  body: JSON.stringify({ message: 'what does this project use?' }),
})
const createdBody = await createdChat.json()
const chatId = createdBody.session?.id
check('a chat session is created and its first turn starts', createdChat.status === 202 && !!chatId, `status ${createdChat.status}`)
const listedChats = await (await api(chats)).json()
check('the new chat is listed', listedChats.sessions?.some((s) => s.id === chatId))
let opened = null
for (let i = 0; i < 40; i++) {
  opened = await (await api(`${chats}/${chatId}`)).json()
  if (!opened.pending) break
  await sleep(250)
}
check(
  'the stored turn completes and abstains honestly with nothing to answer from',
  opened?.messages?.length === 2 && opened.messages[1].status === 'complete' && opened.messages[1].reply?.abstained === true,
  JSON.stringify(opened).slice(0, 200),
)
const removed = await api(`${chats}/${chatId}`, { method: 'DELETE' })
const gone = await api(`${chats}/${chatId}`)
check('a deleted chat is gone', removed.ok && gone.status === 404, `delete ${removed.status}, get ${gone.status}`)

// Files in chat and a longer message.
const models = await (await api('/api/v1/models')).json()
check(
  'the server says the message limit and the largest file it takes',
  models.message_chars === 100000 && models.upload_max_bytes === 100 * 1024 * 1024,
  JSON.stringify({ c: models.message_chars, b: models.upload_max_bytes }),
)
const files = `/api/v1/projects/${live.id}/chat-attachments`
const note = await api(`${files}?name=${encodeURIComponent('plan notes.md')}`, {
  method: 'POST',
  body: '# Plan\nRegional desks own bulk enquiries.',
  headers: { 'content-type': 'text/markdown' },
})
const noteBody = await note.json()
check(
  'a text file is uploaded as raw bytes and read as text',
  note.status === 201 && noteBody.attachment?.kind === 'text' && noteBody.attachment?.chars === 41,
  JSON.stringify(noteBody).slice(0, 200),
)
const blob = await api(`${files}?name=data.bin`, {
  method: 'POST',
  body: Buffer.alloc(3 * 1024 * 1024, 0),
  headers: { 'content-type': 'application/octet-stream' },
})
const blobBody = await blob.json()
check(
  'a 3 MB file passes the upload route (past the 2 MB JSON limit) and is kept as binary',
  blob.status === 201 && blobBody.attachment?.kind === 'binary' && blobBody.attachment?.size === 3 * 1024 * 1024,
  `status ${blob.status} ${JSON.stringify(blobBody).slice(0, 120)}`,
)
// A 1×1 PNG: an image no configured model reads here (none is configured).
const png = await api(`${files}?name=dot.png`, {
  method: 'POST',
  body: Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==', 'base64'),
  headers: { 'content-type': 'image/png' },
})
const pngBody = await png.json()
const imageSent = await api(chats, { method: 'POST', body: JSON.stringify({ message: 'what is it?', attachments: [pngBody.attachment?.id] }) })
const imageRefusal = await imageSent.json()
check(
  'an image is refused when sent to no model that reads images, and stays unsent',
  pngBody.attachment?.kind === 'image' && imageSent.status === 422 && imageRefusal.error === 'model_cannot_read_file' &&
    (await api(`${files}/${pngBody.attachment?.id}`, { method: 'DELETE' })).status === 204,
  `${pngBody.attachment?.kind} ${imageSent.status} ${JSON.stringify(imageRefusal).slice(0, 160)}`,
)
const noteId = noteBody.attachment?.id
const fetched = await api(`${files}/${noteId}`)
check(
  'a file downloads as an attachment, never rendered',
  fetched.ok &&
    (await fetched.text()).startsWith('# Plan') &&
    fetched.headers.get('content-type') === 'text/plain; charset=utf-8' &&
    fetched.headers.get('content-disposition') === 'attachment; filename="plan notes.md"',
  `${fetched.status} ${fetched.headers.get('content-type')} ${fetched.headers.get('content-disposition')}`,
)
const filesOnly = await api(chats, { method: 'POST', body: JSON.stringify({ message: '', attachments: [noteId] }) })
const filesOnlyBody = await filesOnly.json()
check(
  'a question may be only files; the chat is named after them',
  filesOnly.status === 202 && filesOnlyBody.session?.title === 'plan notes.md',
  JSON.stringify(filesOnlyBody).slice(0, 160),
)
const fileChat = filesOnlyBody.session?.id
let withFile = null
for (let i = 0; i < 40; i++) {
  withFile = await (await api(`${chats}/${fileChat}`)).json()
  if (!withFile.pending) break
  await sleep(250)
}
check(
  'the sent message shows its file',
  withFile?.messages?.[0]?.attachments?.[0]?.name === 'plan notes.md',
  JSON.stringify(withFile?.messages?.[0]).slice(0, 200),
)
const resend = await api(chats, { method: 'POST', body: JSON.stringify({ message: 'again', attachments: [noteId] }) })
check(
  'a file goes with one question only',
  resend.status === 404 && (await resend.json()).error === 'attachment_not_found',
  `status ${resend.status}`,
)
const longQuestion = await api(chats, { method: 'POST', body: JSON.stringify({ message: 'a'.repeat(50000) }) })
const longBody = await longQuestion.json()
check('a 50 000-character question is taken (the limit was 4 000)', longQuestion.status === 202, `status ${longQuestion.status}`)
await api(`${chats}/${longBody.session?.id}`, { method: 'DELETE' })
await api(`${chats}/${fileChat}`, { method: 'DELETE' })
const fileGone = await api(`${files}/${noteId}`)
check('deleting the chat deletes its files', fileGone.status === 404, `status ${fileGone.status}`)
const unsentGone = await api(`${files}/${blobBody.attachment?.id}`, { method: 'DELETE' })
check('an unsent file can be removed', unsentGone.status === 204, `status ${unsentGone.status}`)

const search = await api(`/api/v1/projects/${live.id}/search`, {
  method: 'POST',
  body: JSON.stringify({ query: 'anything', limit: 10 }),
})
const searchBody = await search.json()
check('search answers with an explicit empty result', search.ok && Array.isArray(searchBody.items))

const badLimit = await api(`/api/v1/projects/${live.id}/search`, {
  method: 'POST',
  body: JSON.stringify({ query: 'anything', limit: 5000 }),
})
check('an out-of-range search limit is refused, not clamped', badLimit.status === 400)

const publicExport = await api(`/api/v1/projects/${live.id}/exports/preview`, {
  method: 'POST',
  body: JSON.stringify({ audience: 'public' }),
})
check('a public export audience is refused in local mode', !publicExport.ok, `status ${publicExport.status}`)

// --- review queue durability ------------------------------------------------
const side = (object_value) => ({
  subject: 'e2e',
  predicate: 'uses',
  object_value,
  statement: `e2e uses ${object_value}`,
  kind: 'decision',
  modality: 'asserted',
  evidence: [],
})
const proposal = await (
  await api(`/api/v1/projects/${live.id}/proposals`, {
    method: 'POST',
    body: JSON.stringify({
      project_id: live.id,
      title: 'e2e proposal',
      relationship: 'scoped_variation',
      candidate: side('token bucket'),
      neighbor: side('leaky bucket'),
      missing_information: [],
    }),
  })
).json()
check('a proposal is created', Boolean(proposal.id))

const stale = await api(`/api/v1/projects/${live.id}/proposals/${proposal.id}/resolve`, {
  method: 'POST',
  body: JSON.stringify({ proposal_version: 99, decision: 'keep_current' }),
})
check('a stale-version decision is refused', stale.status === 409, `status ${stale.status}`)

const resolved = await api(`/api/v1/projects/${live.id}/proposals/${proposal.id}/resolve`, {
  method: 'POST',
  body: JSON.stringify({ proposal_version: 1, decision: 'keep_current', reviewer_note: 'e2e' }),
})
check('a decision at the right version is accepted', resolved.ok)

// --- review inbox: shown once, staged, submitted together --------------------
const empty = { subject: '', predicate: '', object_value: null, statement: '', kind: '', modality: '', evidence: [] }
const fresh = await (
  await api(`/api/v1/projects/${live.id}/proposals`, {
    method: 'POST',
    body: JSON.stringify({
      project_id: live.id,
      title: 'e2e uses rabbitmq',
      relationship: 'new',
      candidate: side('rabbitmq'),
      neighbor: empty,
      missing_information: [],
    }),
  })
).json()
const inbox1 = await (await api(`/api/v1/projects/${live.id}/review/inbox`)).json()
check(
  'the inbox shows what still needs a person, and not what was decided',
  inbox1.waiting?.some((i) => i.id === fresh.id) &&
    ![...(inbox1.conflicts ?? []), ...(inbox1.waiting ?? []), ...(inbox1.added ?? [])].some((i) => i.id === proposal.id),
  JSON.stringify(inbox1).slice(0, 200),
)
const submission = await api(`/api/v1/projects/${live.id}/review/submissions`, {
  method: 'POST',
  body: JSON.stringify({ items: [{ proposal_id: fresh.id, proposal_version: 1, action: 'approve' }] }),
})
const submissionBody = await submission.json()
check('a submission is accepted for the background agent', submission.status === 202, `status ${submission.status}`)
let applied = null
for (let i = 0; i < 40; i++) {
  applied = await (await api(`/api/v1/projects/${live.id}/review/submissions/${submissionBody.submission_id}`)).json()
  if (applied.status === 'applied' || applied.status === 'failed') break
  await sleep(250)
}
check(
  'the background agent applies the decision and says why memory was not rewritten without a model',
  applied?.status === 'applied' &&
    applied.results?.[0]?.outcome === 'applied' &&
    String(applied.memory_status).startsWith('skipped'),
  JSON.stringify(applied).slice(0, 200),
)
const inbox2 = await (await api(`/api/v1/projects/${live.id}/review/inbox`)).json()
check('a decided item is not shown again', !inbox2.waiting?.some((i) => i.id === fresh.id))

// --- custom agents ---------------------------
const agentRes = await api(`/api/v1/projects/${live.id}/agents`, {
  method: 'POST',
  body: JSON.stringify({
    name: 'E2E checker',
    instructions: 'Say whether the service is up.',
    variables: [{ name: 'SERVICE_TOKEN', secret: true, value: '' }],
  }),
})
const agentBody = agentRes.ok ? await agentRes.json() : {}
check(
  'a custom agent is created, tagged default, waiting for its variable',
  agentRes.status === 201 && agentBody.ready === false && agentBody.missing?.[0] === 'SERVICE_TOKEN' && agentBody.tags?.[0] === 'default',
  JSON.stringify(agentBody).slice(0, 200),
)
const refusedRun = await api(`/api/v1/projects/${live.id}/agents/${agentBody.id}/runs`, {
  method: 'POST',
  body: JSON.stringify({ message: 'go' }),
})
check('it does not run until the variable has a value', refusedRun.status === 409, `status ${refusedRun.status}`)

// --- connectors ---------------------------------
const connectorsRes = await api('/api/v1/connectors')
const connectorsBody = connectorsRes.ok ? await connectorsRes.json() : {}
check(
  'the Connectors page lists GitHub, Atlassian, Slack, Google Drive and Google Chat, with no MCP or built-in choice',
  connectorsBody.mode === 'local' &&
    connectorsBody.connectors?.map((c) => c.id).join(',') === 'github,atlassian,slack,google_drive,google_chat' &&
    !JSON.stringify(connectorsBody).includes('official'),
  JSON.stringify(connectorsBody).slice(0, 200),
)
const badToken = await api('/api/v1/connectors/slack', {
  method: 'PUT',
  body: JSON.stringify({ values: { SLACK_BOT_TOKEN: 'not-a-bot-token' } }),
})
check('a token that is not what the platform issues is refused', badToken.status === 400, `status ${badToken.status}`)
const signInNoApp = await api('/api/v1/connectors/google_drive/oauth/start', {
  method: 'POST',
  body: JSON.stringify({ origin: base }),
})
check(
  'Sign in with Google needs an OAuth app first, and says so',
  signInNoApp.status === 409 && (await signInNoApp.json()).error === 'no_oauth_app',
  `status ${signInNoApp.status}`,
)
const appSet = await api('/api/v1/connectors/apps/google', {
  method: 'PUT',
  body: JSON.stringify({ client_id: 'e2e-client.apps.googleusercontent.com' }),
})
const googleSignIn = await api('/api/v1/connectors/google_drive/oauth/start', {
  method: 'POST',
  body: JSON.stringify({ origin: base }),
})
const signInBody = googleSignIn.ok ? await googleSignIn.json() : {}
check(
  'with the owner’s app, Sign in with Google goes to Google with read-only Drive scope and a loopback callback',
  appSet.ok &&
    String(signInBody.authorize_url).startsWith('https://accounts.google.com/o/oauth2/v2/auth?') &&
    String(signInBody.authorize_url).includes('drive.readonly') &&
    signInBody.redirect_uri === `${base}/api/v1/connectors/google/oauth/callback`,
  JSON.stringify(signInBody).slice(0, 240),
)
const forgedSignIn = await request(`${base}/api/v1/connectors/google/oauth/callback?code=x&state=forged`)
const forgedPage = await forgedSignIn.text()
check(
  'a sign-in callback with a forged state is refused (no session needed to reach it)',
  forgedSignIn.status === 200 && forgedPage.includes('unknown or was already used'),
  `status ${forgedSignIn.status}`,
)
const driveLinked = await api(`/api/v1/projects/${live.id}/links`, {
  method: 'POST',
  body: JSON.stringify({ url: 'https://drive.google.com/drive/folders/1E2eFolderIdAbCdEf' }),
})
const projectConnectors = await (await api(`/api/v1/projects/${live.id}/connectors`)).json()
const drive = projectConnectors.connectors?.find((c) => c.id === 'google_drive')
check(
  'a Google Drive folder link turns the Google Drive connector on for the project',
  driveLinked.status === 201 && drive?.enabled === true,
  `link ${driveLinked.status}, ${JSON.stringify(drive).slice(0, 160)}`,
)
const onChat = await api(`/api/v1/projects/${live.id}/connectors/google_chat`, {
  method: 'PUT',
  body: JSON.stringify({ enabled: true }),
})
check('the project turns a connector on', onChat.ok, `status ${onChat.status}`)
const connectorCli = execFileSync(
  korestra,
  ['connector', '--data-dir', dataDir, '--database-url', dbUrl, 'disable', 'google_chat', '--project', 'e2e-live'],
  { encoding: 'utf8' },
)
const afterCli = await (await api(`/api/v1/projects/${live.id}/connectors`)).json()
check(
  'korestra connector disable turns it off again',
  /off for e2e-live/.test(connectorCli) && afterCli.connectors?.find((c) => c.id === 'google_chat')?.enabled === false,
  connectorCli.slice(0, 120),
)

// --- excluded places -----
const badExclude = await api(`/api/v1/projects/${live.id}/excludes`, {
  method: 'PUT',
  body: JSON.stringify({ excludes: ['https://acme.atlassian.net/issues/?filter=10001'] }),
})
check('a Jira filter is refused as an excluded place', badExclude.status === 422, `status ${badExclude.status}`)
const putExcludes = await api(`/api/v1/projects/${live.id}/excludes`, {
  method: 'PUT',
  body: JSON.stringify({ excludes: ['https://acme.slack.com/archives/C0HRTEAM12', 'acme/payroll', 'PAY-7'] }),
})
const excludesBody = putExcludes.ok ? await putExcludes.json() : {}
check(
  'excluded places are saved from a link, a repository and an issue key',
  putExcludes.status === 200 &&
    excludesBody.excludes?.map((e) => e.kind).join(',') === 'slack_channel,repository,jira_issue' &&
    excludesBody.can_manage === true,
  JSON.stringify(excludesBody).slice(0, 240),
)
const excludesCli = execFileSync(
  korestra,
  ['project', '--data-dir', dataDir, '--database-url', dbUrl, 'excludes', '--project', 'e2e-live', '--remove', 'PAY-7'],
  { encoding: 'utf8' },
)
check(
  'korestra project excludes lists and changes the same list',
  /never read/.test(excludesCli) && /acme\/payroll/.test(excludesCli) && !/PAY-7/.test(excludesCli),
  excludesCli.slice(0, 200),
)

const rows = execFileSync(
  join(pgBin, 'psql'),
  ['-qAt', dbUrl, '-c', `SELECT count(*) FROM review_decisions WHERE proposal_id = '${proposal.id}'`],
  { encoding: 'utf8' },
).trim()
check('the decision is recorded in the canonical ledger', rows === '1', `rows=${rows}`)

// --- restart: the queue survives -------------------------------------------
serve.kill('SIGTERM')
await sleep(1500)
const webPort2 = await freePort()
const serve2 = spawn(korestra, ['serve', '--mode', 'local', '--port', String(webPort2), '--data-dir', dataDir], {
  // Reference search would reach real tools with whatever credentials the
  // shell holds: off here, exercised by its own tests and drill.
  env: { ...serviceEnv, KORESTRA_DATABASE_URL: dbUrl, KORESTRA_WEB_DIST: dist, KORESTRA_WIDE_SEARCH: 'off' },
  stdio: ['ignore', 'pipe', 'pipe'],
})
children.push(serve2)
let log2 = ''
serve2.stdout.on('data', (d) => (log2 += d))
serve2.stderr.on('data', (d) => (log2 += d))
const base2 = `http://127.0.0.1:${webPort2}`
const up2 = await waitFor(async () => Boolean((await request(`${base2}/api/v1/health`)).status))
check('the service restarts against the same ledger, a deleted project beside the live one', up2, log2.slice(-300))
if (up2) {
  const nonce2 = (log2.match(/bootstrap=([0-9a-f]+)/) ?? [])[1]
  const session2 = (
    await (
      await request(`${base2}/api/v1/bootstrap`, {
        method: 'POST',
        headers: { 'content-type': 'application/json', Origin: base2 },
        body: JSON.stringify({ nonce: nonce2 }),
      })
    ).json()
  ).session
  const headers2 = { Origin: base2, 'x-korestra-session': session2 }
  const still = await (await request(`${base2}/api/v1/project`, { headers: headers2 })).json()
  check('after a restart the project is the same one', still.id === live.id, JSON.stringify(still).slice(0, 120))
  const delta = await (await request(`${base2}/api/v1/projects/${live.id}/delta`, { headers: headers2 })).json()
  const items = (delta.groups ?? []).flatMap((g) => g.items ?? [])
  check(
    'the reviewed proposal survives a restart with its decision',
    items.some((i) => i.id === proposal.id && i.status === 'resolved'),
    JSON.stringify(items).slice(0, 160),
  )
}

// --- backup and verify ------------------------------------------------------
serve2.kill('SIGTERM')
await sleep(1000)
const backupOut = execFileSync(korestra, ['backup', '--data-dir', dataDir, '--database-url', dbUrl], {
  encoding: 'utf8',
})
const archive = (backupOut.match(/(\S*korestra-backup-[0-9TZ]+(?:-[0-9a-f]+)?)/) ?? [])[1]
check('a backup archive is produced', Boolean(archive), backupOut.trim().slice(0, 120))
if (archive) {
  const verify = execFileSync(
    korestra,
    ['restore', '--archive', archive, '--data-dir', dataDir, '--database-url', dbUrl, '--verify-only'],
    { encoding: 'utf8' },
  )
  check('the archive verifies with suppression tables present', /suppression_tables_present:\s*true/.test(verify))
  check('verify-only restores nothing', /nothing was restored/i.test(verify))
}

// --- team mode: one organization, one project, people sign in -----------------
// The same binary, another database,
// bound to every interface, built-in accounts, the one organization.
{
  execFileSync(join(pgBin, 'createdb'), ['-h', '127.0.0.1', '-p', String(pgPort), '-U', 'korestra', 'korestra_shared'])
  const ownerUrl = `postgres://korestra@127.0.0.1:${pgPort}/korestra_shared`
  const sharedPort = await freePort()
  const sharedBase = `http://127.0.0.1:${sharedPort}`
  const sharedEnv = (extra) => ({
    ...serviceEnv,
    KORESTRA_DATABASE_URL: ownerUrl,
    KORESTRA_WEB_DIST: dist,
    KORESTRA_SECRETS_KEY: 'e2e-secrets-key-0123456789abcdef0123456789',
    KORESTRA_OBJECT_MASTER_KEY: 'e2e-object-key-0123456789abcdef0123456789',
    KORESTRA_PUBLIC_URL: sharedBase,
    KORESTRA_BIND: '0.0.0.0',
    // Read by nothing now: the administrator is made on the setup screen.
    KORESTRA_ADMIN_EMAIL: 'env-admin@e2e.test',
    KORESTRA_ADMIN_PASSWORD: 'env admin password',
    KORESTRA_WORKER: 'off',
    ...extra,
  })
  const refusal = (args, env) => {
    try {
      execFileSync(korestra, args, { env, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'], timeout: 30000 })
      return null
    } catch (e) {
      return String(e.stderr ?? '') + String(e.stdout ?? '')
    }
  }
  const sharedDir = join(work, 'shared-data')
  const plain = refusal(
    ['serve', '--mode', 'shared', '--port', String(await freePort()), '--data-dir', sharedDir],
    sharedEnv({ KORESTRA_PUBLIC_URL: 'http://10.20.30.40:8787' }),
  )
  check('shared mode refuses a plain-HTTP public address without KORESTRA_ALLOW_HTTP', /plain HTTP/.test(plain ?? ''), (plain ?? 'started').slice(0, 160))
  const localDir = refusal(
    ['serve', '--mode', 'shared', '--port', String(await freePort()), '--data-dir', dataDir],
    sharedEnv({}),
  )
  check('shared mode refuses a local install’s data directory', /LOCAL install/.test(localDir ?? ''), (localDir ?? 'started').slice(0, 160))

  const startShared = () => {
    const child = spawn(korestra, ['serve', '--mode', 'shared', '--port', String(sharedPort), '--data-dir', sharedDir], {
      env: sharedEnv({}),
      stdio: ['ignore', 'pipe', 'pipe'],
    })
    children.push(child)
    child.log = ''
    child.stdout.on('data', (d) => (child.log += d))
    child.stderr.on('data', (d) => (child.log += d))
    return child
  }
  let shared = startShared()
  const sharedUp = await waitFor(async () => (await request(`${sharedBase}/healthz`)).ok)
  check('shared mode starts on an empty database', sharedUp, shared.log.slice(-300))
  check('it listens on every interface', /listening on 0\.0\.0\.0:/.test(shared.log), shared.log.slice(0, 200))
  const call = async (method, path, session, body) => {
    const r = await request(sharedBase + path, {
      method,
      headers: { Origin: sharedBase, ...(session ? { 'x-korestra-session': session } : {}) },
      body: body ? JSON.stringify(body) : undefined,
    })
    const text = await r.text()
    let json = null
    try {
      json = JSON.parse(text)
    } catch {
      /* not json */
    }
    return { status: r.status, json }
  }
  const spa = await request(`${sharedBase}/`)
  check('the built SPA is served in shared mode', spa.ok && (await spa.text()).includes('<div id="root">'))
  check('nothing is answered without signing in', (await call('GET', '/api/v1/project')).status === 401)
  const config = await call('GET', '/api/v1/auth/config')
  check(
    'people sign in with a password; nobody has an account yet',
    config.status === 200 &&
      Object.keys(config.json ?? {}).sort().join(',') === 'min_password_chars,mode,program,self_signup,setup_required' &&
      config.json.mode === 'shared' &&
      config.json.program === 'korestra' &&
      config.json.self_signup === false &&
      config.json.min_password_chars === 10 &&
      config.json.setup_required === true,
    JSON.stringify(config.json),
  )
  const fromEnv = await call('POST', '/api/v1/auth/login', null, { email: 'env-admin@e2e.test', password: 'env admin password' })
  check('no administrator comes from the environment', fromEnv.status === 401, String(fromEnv.status))
  const setupCode = (shared.log.match(/setup code: ([A-Z0-9]{4}-[A-Z0-9]{4}-[A-Z0-9]{4})/) ?? [])[1]
  check('the first start prints a one-use setup code', !!setupCode, shared.log.slice(-400))
  const wrongCode = await call('POST', '/api/v1/auth/setup', null, {
    setup_code: 'AAAA-BBBB-CCCC',
    email: 'admin@e2e.test',
    password: 'e2e admin password',
  })
  check('a wrong setup code is refused', wrongCode.status === 403, String(wrongCode.status))
  const admin = await call('POST', '/api/v1/auth/setup', null, {
    setup_code: setupCode,
    email: 'admin@e2e.test',
    password: 'e2e admin password',
    name: 'Admin',
    org_name: 'Alpha',
  })
  check(
    `the setup screen makes the ${PRODUCT} administrator and names the organization`,
    admin.status === 201 && admin.json?.account?.platform_admin === true && admin.json?.current_org?.name === 'Alpha',
    JSON.stringify(admin.json).slice(0, 200),
  )
  const setupAgain = await call('POST', '/api/v1/auth/setup', null, {
    setup_code: setupCode,
    email: 'other@e2e.test',
    password: 'e2e other password',
  })
  check('setup happens once', setupAgain.status === 409, String(setupAgain.status))
  const adminSession = admin.json?.session
  const notYet = await call('GET', '/api/v1/project', adminSession)
  check('the organization has no project until it is set up', notYet.status === 404, String(notYet.status))
  const anaInvite = await call('POST', '/api/v1/org/invites', adminSession, { email: 'ana@alpha.test' })
  const ana = await call('POST', `/api/v1/auth/invite/${(anaInvite.json?.invite_url ?? '').split('#invite=')[1]}/accept`, null, {
    email: 'ana@alpha.test',
    password: 'ana long password',
    name: 'Ana',
  })
  check('the administrator invites someone, who accepts', anaInvite.status === 201 && ana.status === 200 && ana.json?.current_org?.name === 'Alpha')
  const anaSession = ana.json?.session
  const anaSetsUp = await call('PUT', '/api/v1/project', anaSession, { name: 'Alpha Project' })
  check('a member does not set the project up', anaSetsUp.status === 403, String(anaSetsUp.status))
  const project = await call('PUT', '/api/v1/project', adminSession, { name: 'Alpha Project', description: 'Card payments.' })
  check('the administrator sets the project up', project.status === 201, String(project.status))
  const pid = project.json?.id
  const anaReads = await call('GET', '/api/v1/project', anaSession)
  check(
    'whoever joined before reads it, and may not change it',
    anaReads.status === 200 && anaReads.json?.id === pid && anaReads.json?.access?.read === true && anaReads.json?.access?.manage === false,
    JSON.stringify(anaReads.json).slice(0, 200),
  )
  const saved = await call('PUT', `/api/v1/projects/${pid}/settings`, adminSession, {
    settings: { LLM_MODEL: 'alpha-model', GITHUB_TOKEN: 'ghp-e2e-not-real' },
  })
  const settings = await call('GET', `/api/v1/projects/${pid}/settings`, adminSession)
  check(
    'the project keeps its own settings and never sends a secret back',
    saved.status === 200 && JSON.stringify(settings.json).includes('alpha-model') && !JSON.stringify(settings.json).includes('ghp-e2e'),
  )
  const bob = await call('POST', '/api/v1/auth/signup', null, {
    email: 'bob@beta.test',
    password: 'bob long password',
  })
  check('nobody signs up without an invitation', bob.status !== 201 && !bob.json?.session, String(bob.status))

  // A restart on the same database: everything is still there, nothing twice.
  shared.kill('SIGTERM')
  await sleep(1200)
  shared = startShared()
  await waitFor(async () => (await request(`${sharedBase}/healthz`)).ok)
  const again = await call('POST', '/api/v1/auth/login', null, { email: 'ana@alpha.test', password: 'ana long password' })
  const found = await call('GET', '/api/v1/project', again.json?.session)
  check('after a restart people sign in and find the project', again.status === 200 && found.json?.id === pid)
  check('a restart with accounts prints no setup code', !/setup code:/.test(shared.log), shared.log.slice(-300))
  const counts = execFileSync(
    join(pgBin, 'psql'),
    ['-qAt', ownerUrl, '-c', 'SELECT (SELECT count(*) FROM tenants) || \',\' || (SELECT count(*) FROM projects)'],
    { encoding: 'utf8' },
  ).trim()
  check('a restart makes nothing twice: one organization, one project', counts === '1,1', counts)
  shared.kill('SIGTERM')
}

console.log(`\ne2e: ${passed} passed, ${failures.length} failed`)
if (failures.length) {
  console.error(failures.map((f) => `  - ${f}`).join('\n'))
}
// The spawned postgres and service keep the event loop alive, so exit
// explicitly rather than hanging after the last check.
cleanup()
process.exit(failures.length ? 1 : 0)
