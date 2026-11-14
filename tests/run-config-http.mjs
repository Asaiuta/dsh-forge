/**
 * The settings page's host half, mounted through the real cordis fork.
 *
 * The fake-ctx probes elsewhere in this suite prove the pure functions; they
 * cannot catch the two failures that only appear on a real context:
 *
 *  1. `inject` is a sibling export, not part of `apply`. Mounting `apply` alone
 *     drops it, and a service then reads as missing even though it was provided.
 *  2. `ctx.webServer` goes through the context proxy. A service that is neither
 *     injected nor provided throws on the property read instead of yielding
 *     `undefined`, so the route would never register and nothing would say why.
 *
 * Both are covered by mounting the module namespace (`{ name, inject, apply }`)
 * against a real `Context` with both services provided, then calling the handler
 * the way the web server does.
 */

import assert from 'node:assert/strict'
import { mkdtempSync, rmSync } from 'node:fs'
import path from 'node:path'
import { Readable } from 'node:stream'
import { fileURLToPath } from 'node:url'
import { createRequire } from 'node:module'

const require = createRequire(import.meta.url)
const { Context } = require('@deepseek-ai/cordis')
const module = await import(new URL('../lib/http-plugin.js', import.meta.url).href)

/** Repository root; the ledger probes mint their throwaway workspaces here. */
const repoRoot = fileURLToPath(new URL('..', import.meta.url))

let passed = 0
function ok(label) {
  passed++
  console.log(`  ok ${passed} - ${label}`)
}

/** A request the handler can `for await` over, with a method and a URL on it. */
function request(method, body, url = '/forge-config') {
  const stream = Readable.from(body === undefined ? [] : [Buffer.from(JSON.stringify(body))])
  stream.method = method
  stream.url = url
  return stream
}

/** A response that records what the handler wrote. */
function reply() {
  const seen = { status: 0, headers: null, body: '' }
  return {
    seen,
    res: {
      writeHead(status, headers) {
        seen.status = status
        seen.headers = headers
      },
      end(body) {
        seen.body = body ?? ''
      },
    },
  }
}

const routes = []
const edits = []
let currentConfig = { surface: 'retrieval' }
let rows = [{ options: { id: 'dsh-forge', name: 'dsh-forge', config: currentConfig } }]

const ctx = new Context()
ctx.provide('webServer', {
  register(route) {
    routes.push(route)
    return () => {}
  },
})
ctx.provide('configEditor', {
  entries: () => rows,
  async edit(entry, change) {
    const written = change(entry.options.config, {})
    edits.push(written)
    currentConfig = written
    rows = rows.map(row => row === entry ? { options: { ...row.options, config: written } } : row)
  },
})

ctx.plugin({ name: module.name, inject: module.inject, apply: module.apply })
await new Promise((resolve) => setImmediate(resolve))

// Settings, ledger, projects and the existing Git route; no duplicate routes.
assert.equal(routes.length, 5, `expected config, ledger, projects, operations and Git routes, got ${routes.length}`)
assert.deepEqual(routes.map(route => route.path).sort(), ['/forge-config', '/forge-git', '/forge-ledger', '/forge-operations', '/forge-projects'])
const configRoute = routes.find((route) => route.path === '/forge-config')
const ledgerRoute = routes.find((route) => route.path === '/forge-ledger')
const projectsRoute = routes.find((route) => route.path === '/forge-projects')
assert.ok(configRoute !== undefined && ledgerRoute !== undefined && projectsRoute !== undefined, 'all three routes must be registered')
assert.equal(configRoute.kind, 'exact')
assert.equal(ledgerRoute.kind, 'exact')
assert.equal(projectsRoute.kind, 'exact')
ok('config, ledger and projects register exactly once as exact host routes')

const handler = configRoute.handler

// --- GET ------------------------------------------------------------------
{
  const { seen, res } = reply()
  await handler(request('GET'), res)
  assert.equal(seen.status, 200, seen.body)
  // Exact response schema now includes the independently saved selector field.
  assert.deepEqual(JSON.parse(seen.body).state, { surface: 'retrieval', hideBuiltinTools: true, harnessmmEnabled: false, harnessmmSelector: 'abstain', harnessmmAvailable: false, harnessmmActive: false })
  ok('GET answers the row’s own values')
}

// --- POST: a legal save reaches configEditor.edit --------------------------
{
  const { seen, res } = reply()
  await handler(request('POST', { surface: 'full', hideBuiltinTools: true }), res)
  assert.equal(seen.status, 200, seen.body)
  assert.equal(edits.length, 1, 'the save must go through configEditor.edit')
  assert.deepEqual(edits[0], { surface: 'full', hideBuiltinTools: true })
  assert.deepEqual(JSON.parse(seen.body).state, { surface: 'full', hideBuiltinTools: true, harnessmmEnabled: false, harnessmmSelector: 'abstain', harnessmmAvailable: false, harnessmmActive: false })
  ok('POST persists through the editor and echoes what it wrote')
}

// --- POST: a rejected value is the user's to fix, not a server fault -------
{
  const { seen, res } = reply()
  await handler(request('POST', { surface: 'invalid' }), res)
  assert.equal(seen.status, 400, seen.body)
  assert.match(JSON.parse(seen.body).error, /surface/)
  assert.equal(edits.length, 1, 'a refused body must not reach the editor')
  ok('an empty takeover selection is refused with 400')
}

// --- POST: a missing row is named, not swallowed ---------------------------
{
  const saved = rows
  rows = []
  const { seen, res } = reply()
  await handler(request('POST', { surface: 'retrieval' }), res)
  assert.equal(seen.status, 400, seen.body)
  assert.match(JSON.parse(seen.body).error, /dsh-forge/)
  rows = saved
  ok('a profile without the row reports which id is missing')
}

// --- POST: an editor failure is a 500, not a bad request -------------------
{
  const saved = ctx.get('configEditor')
  ctx.set('configEditor', {
    entries: () => rows,
    async edit() {
      throw new Error('profile patch is locked')
    },
  })
  const { seen, res } = reply()
  await handler(request('POST', { surface: 'retrieval' }), res)
  assert.equal(seen.status, 500, seen.body)
  assert.match(JSON.parse(seen.body).error, /locked/)
  ctx.set('configEditor', saved)
  ok('a failed write surfaces as 500 with the host’s message')
}

// --- anything but GET/POST -------------------------------------------------
{
  const { seen, res } = reply()
  await handler(request('DELETE'), res)
  assert.equal(seen.status, 405)
  ok('other methods are refused with 405')
}

// --- ledger: a relative workspace is refused before any store is derived ---
{
  const { seen, res } = reply()
  await ledgerRoute.handler(request('GET', undefined, '/forge-ledger?workspace=relative/dir'), res)
  assert.equal(seen.status, 400, seen.body)
  assert.match(JSON.parse(seen.body).error, /绝对路径/)
  ok('the ledger route refuses a relative workspace instead of guessing one')
}

// --- ledger: a workspace with no history answers with an empty list --------
{
  const empty = mkdtempSync(path.join(repoRoot, '.tmp-ledger-'))
  try {
    const { seen, res } = reply()
    await ledgerRoute.handler(request('GET', undefined, `/forge-ledger?workspace=${encodeURIComponent(empty)}`), res)
    assert.equal(seen.status, 200, seen.body)
    assert.deepEqual(JSON.parse(seen.body).batches, [])
    ok('a workspace without history lists nothing rather than failing')
  } finally {
    rmSync(empty, { recursive: true, force: true })
  }
}

// --- ledger: a batch that does not exist is a 404, not an empty page -------
{
  const empty = mkdtempSync(path.join(repoRoot, '.tmp-ledger-'))
  try {
    const { seen, res } = reply()
    await ledgerRoute.handler(request('GET', undefined, `/forge-ledger?workspace=${encodeURIComponent(empty)}&batch=7`), res)
    assert.equal(seen.status, 404, seen.body)
    assert.match(JSON.parse(seen.body).error, /#7/)
    ok('an unknown batch id is a 404 with the id in the message')
  } finally {
    rmSync(empty, { recursive: true, force: true })
  }
}

// Each UI autosave submits one HarnessMM field, never a combined settings draft.
async function call(method, body) {
  const { seen, res } = reply()
  await handler(request(method, body), res)
  return { status: seen.status, ...JSON.parse(seen.body) }
}
async function refused(body, pattern = /./) {
  const before = structuredClone(rows)
  const editCount = edits.length
  const result = await call('POST', body)
  assert.equal(result.status, 400, JSON.stringify(result))
  assert.match(result.error, pattern)
  assert.deepEqual(rows, before, 'a rejected request must preserve both rows')
  assert.equal(edits.length, editCount, 'a rejected request must not commit an edit')
}
for (const body of [{ harnessmmEnabled: true }, { harnessmmSelector: 'model' }]) await refused(body, /HarnessMM/)
rows.push({ options: { id: 'dsh-forge-harnessmm', name: 'unrelated-plugin', config: {} } })
for (const body of [{ harnessmmEnabled: false }, { harnessmmSelector: 'model' }]) await refused(body, /HarnessMM/)
assert.equal((await call('GET')).state.harnessmmAvailable, false)
assert.equal((await call('GET')).state.harnessmmSelector, 'abstain')
rows.pop()
ok('missing or wrong plugin row cannot be edited through either HarnessMM field')

rows.push({ options: { id: 'dsh-forge-harnessmm', name: 'dsh-forge/harnessmm', config: { enabled: false, extra: { preserve: 7 } } } })
const mainBefore = rows[0]
let result = await call('GET')
assert.equal(result.status, 200)
assert.equal(result.state.harnessmmSelector, 'abstain')
assert.equal(result.state.harnessmmAvailable, true)
assert.deepEqual(rows[1].options.config, { enabled: false, extra: { preserve: 7 } }, 'GET must not persist a default')
result = await call('POST', { harnessmmSelector: 'model' })
assert.equal(result.status, 200)
assert.deepEqual(result.state, { surface: 'full', hideBuiltinTools: true, harnessmmEnabled: false, harnessmmSelector: 'model', harnessmmAvailable: true, harnessmmActive: false })
assert.equal(rows[0], mainBefore)
assert.deepEqual(rows[1].options.config, { enabled: false, selector: 'model', extra: { preserve: 7 } })
assert.equal((await call('GET')).state.harnessmmSelector, 'model')
ok('selector autosave works while disabled, preserves advanced options and leaves the main row untouched')

result = await call('POST', { harnessmmEnabled: true })
assert.equal(result.status, 200)
assert.equal(result.state.harnessmmEnabled, true)
assert.equal(result.state.harnessmmSelector, 'model')
assert.equal(result.state.harnessmmActive, false)
assert.equal(result.state.harnessmmAvailable, true)
assert.equal(rows[0], mainBefore)
assert.deepEqual(rows[1].options.config, { enabled: true, selector: 'model', extra: { preserve: 7 } })
ok('toggle persists only enabled, preserves the chosen selector and does not claim activation')

const unprovide = ctx.provide('forgeHarnessmm', { active: true })
assert.equal((await call('GET')).state.harnessmmActive, true)
for (const selector of ['abstain', 'model']) {
  result = await call('POST', { harnessmmSelector: selector })
  assert.equal(result.status, 200)
  assert.equal(result.state.harnessmmSelector, selector)
  assert.equal(result.state.harnessmmEnabled, true)
  assert.equal(result.state.harnessmmActive, true)
  assert.equal(rows[0], mainBefore)
  assert.deepEqual(rows[1].options.config, { enabled: true, selector, extra: { preserve: 7 } })
  assert.equal((await call('GET')).state.harnessmmSelector, selector)
}
ok('both selector values round-trip through the live Cordis handler without changing enabled')

const schedulerBefore = rows[1]
result = await call('POST', { surface: 'retrieval', hideBuiltinTools: false })
assert.equal(result.status, 200)
assert.deepEqual(result.state, { surface: 'retrieval', hideBuiltinTools: false, harnessmmEnabled: true, harnessmmSelector: 'model', harnessmmAvailable: true, harnessmmActive: true })
assert.equal(rows[1], schedulerBefore)
assert.deepEqual(rows[0].options.config, { surface: 'retrieval', hideBuiltinTools: false })
ok('ordinary settings save preserves the complete scheduler row and echoes its selector')

for (const value of [null, 0, 'true', [], {}]) await refused({ harnessmmEnabled: value }, /布尔值/)
for (const value of [null, '', 'MODEL', 'invalid', true, 1, [], {}]) await refused({ harnessmmSelector: value }, /harnessmmSelector|selector/)
for (const body of [
  { harnessmmEnabled: false, surface: 'full' },
  { harnessmmSelector: 'abstain', surface: 'full' },
  { harnessmmEnabled: true, harnessmmSelector: 'model' },
  { harnessmmEnabled: false, harnessmmSelector: 'abstain' },
  { harnessmmEnabled: true, selector: 'abstain' },
  { harnessmmSelector: 'model', extra: 7 },
]) await refused(body, /单独保存/)
// Presence, not truthiness, must route malformed HarnessMM requests away from nextConfig.
await refused({ harnessmmEnabled: null, surface: 'full' })
await refused({ harnessmmSelector: '', surface: 'full' })
assert.equal(rows[1], schedulerBefore)
ok('invalid values, mixed edits and extra keys are 400s without changing either row')

const editorBefore = ctx.get('configEditor')
for (const body of [{ harnessmmSelector: 'abstain' }, { harnessmmEnabled: false }]) {
  const before = structuredClone(rows)
  const stateBefore = (await call('GET')).state
  const editCount = edits.length
  ctx.set('configEditor', { entries: () => rows, async edit() { throw new Error('reload failed') } })
  try {
    result = await call('POST', body)
    assert.equal(result.status, 500)
    assert.match(result.error, /reload failed/)
    assert.deepEqual(rows, before)
    assert.equal(edits.length, editCount)
    assert.deepEqual((await call('GET')).state, stateBefore)
  } finally {
    ctx.set('configEditor', editorBefore)
  }
  result = await call('POST', body)
  assert.equal(result.status, 200, JSON.stringify(result))
  assert.equal(result.state.harnessmmActive, true)
  assert.equal(result.state.harnessmmSelector, 'abstain')
  assert.equal(result.state.harnessmmEnabled, Object.hasOwn(body, 'harnessmmEnabled') ? false : true)
  assert.deepEqual(rows[0].options.config, { surface: 'retrieval', hideBuiltinTools: false })
}
unprovide()
assert.equal((await call('GET')).state.harnessmmActive, false)
assert.deepEqual(rows[1].options.config, { enabled: false, selector: 'abstain', extra: { preserve: 7 } })
ok('failed selector and toggle saves preserve state, then retry successfully without losing fields')

console.log(`\n${passed} checks passed`)
