/**
 * The built-in mask, on a registry that models the host's `view()`/`restrict()`
 * contract. The installed-SDK acceptance suite (`tests/run-builtin-writes.mjs`)
 * needs a pinned host layout that is not installed here; this one pins the
 * behaviour instead: which names are masked, under which session, and why not.
 *
 * The decisive fact, read off the installed `dsh-tools` `view()`: `own` tools are
 * merged unconditionally while only `inherited` names pass `admits()`. So a mask
 * over an inherited name is a scoped `deny`, and forge never re-registers the
 * name it hides — that is what keeps it from colliding with dsh-ops.
 */
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { installBuiltinWrites } from '../src/builtin-writes.ts'

const root = fs.mkdtempSync(path.join(os.tmpdir(), 'forge-mask-'))
const shared = {
  resolve: async (file) => ({ targetKey: path.resolve(file), displayPath: path.resolve(file) }),
  processPath: (target) => target.displayPath,
  processPathFromHostPath: (file) => path.resolve(file),
  stat: async () => ({ version: 'v1', type: 'file', size: 1 }),
  checkedTarget: async (target) => target,
  withLock: async (_key, operation) => operation(),
  sandboxMode: 'enabled',
}

/** The host registry: inherited names, an `own` set, and a scoped deny. */
const agents = []
function makeHost(names) {
  const inherited = new Map(names.map((name) => [name, { parameters: { properties: {} } }]))
  return {
    // Without a lifecycle channel the mask refuses to arm at all: hiding a
    // tool it cannot re-evaluate on a scope change would be a leak.
    on() { return () => {} },
    get(name) { return name === 'agents' ? { list: () => agents } : undefined },
    tools: {
      view(agent) {
        const denied = agent.denied
        const visible = new Map([...inherited].filter(([name]) => !denied.has(name)))
        for (const [name, definition] of agent.owned) visible.set(name, definition)
        return { visible, restrictableNames: new Set(inherited.keys()), registrations: new Map() }
      },
      restrict(filter) {
        const agent = current
        const lifted = []
        for (const name of filter.deny) if (!agent.denied.has(name)) { agent.denied.add(name); lifted.push(name) }
        return () => { for (const name of lifted) agent.denied.delete(name) }
      },
    },
  }
}
let current
function makeAgent(mode) {
  const denied = new Set(), owned = new Map()
  const agent = {
    session: { header: { cwd: root, id: 'a' }, mode },
    denied, owned,
    ctx: {
      get: (name) => name === 'fs' ? shared
        : name === 'sandboxPolicy' ? { resolve: () => ({ mode, workspaceRoot: root }) }
        : name === 'tools' ? host.tools : undefined,
    },
  }
  agents.push(agent)
  return agent
}

// `owned` must hold the very objects the registry shows, or the readiness check
// cannot tell forge's replacement from anyone else's.
const definitions = { ff_edit: {}, ff_file: {}, ff_read: {}, ff_glob: {}, ff_grep: {} }
const host = makeHost(['edit', 'write', 'read', 'glob', 'grep'])
const agent = makeAgent('danger-full-access')
for (const [name, definition] of Object.entries(definitions)) agent.owned.set(name, definition)
current = agent

let passed = 0
const ok = (text) => { console.log(`ok ${++passed} - ${text}`) }
const visible = (name) => host.tools.view(agent).visible.has(name)

const run = (config, target) => {
  const mask = installBuiltinWrites(host, config, new Map(Object.entries(definitions)))
  // Arming happens on install and on every lifecycle event; status() forces a
  // reconcile for the agent asked about, which is what the assertions read.
  assert.equal(typeof mask.status(target), 'string')
  return mask
}

const full = run({ surface: 'full', hideBuiltinTools: true }, agent)
for (const name of ['read', 'edit', 'write', 'glob', 'grep']) assert.equal(visible(name), false, `${name} should be masked`)
ok('full + danger-full-access masks all five replaced tools')

const status = full.status(agent)
assert.match(status, /read: hidden/u)
assert.match(status, /edit: hidden/u)
for (let i = 0; i < 3; i++) full.status(agent)
assert.match(full.status(agent), /read: hidden/u)
ok('reconciling repeatedly is idempotent and reports the same reason')

full.dispose()
assert.equal(visible('read'), true)
assert.equal(visible('edit'), true)
assert.equal(visible('write'), true)
ok('dispose lifts every mask it installed')

// The confined case is the reason the veto is per-name now.
current = makeAgent('workspace-write')
for (const [name, definition] of Object.entries(definitions)) current.owned.set(name, definition)
const confined = run({ surface: 'full', hideBuiltinTools: true }, current)
assert.equal(host.tools.view(current).visible.has('read'), false, 'reading never needs approval, so the duplicate is dead weight')
assert.equal(host.tools.view(current).visible.has('edit'), true, 'a confined session keeps the host approval path')
assert.equal(host.tools.view(current).visible.has('write'), true)
assert.match(confined.status(current), /edit: built-in sandbox escalation retained/u)
ok('a confined session hides read but keeps the escalating write entries')

confined.dispose()
current = makeAgent('danger-full-access')
for (const [name, definition] of Object.entries(definitions)) current.owned.set(name, definition)
const off = run({ surface: 'full', hideBuiltinTools: false }, current)
assert.equal(host.tools.view(current).visible.has('read'), true)
assert.match(off.status(current), /关闭/u)
ok('hideBuiltinTools=false masks nothing and says so')

const retrieval = run({ surface: 'retrieval', hideBuiltinTools: true }, current)
const seen = (name) => host.tools.view(current).visible.has(name)
for (const name of ['read', 'glob', 'grep']) {
  assert.equal(seen(name), false, `${name} is mounted on retrieval, so its built-in is masked too`)
}
assert.equal(seen('edit'), true, 'a retrieval scope has no ff_edit to swap in')
assert.equal(seen('write'), true, 'a retrieval scope has no ff_file to swap in')
assert.match(retrieval.status(current), /retrieval/u)
ok('a retrieval surface masks the retrieval tools and leaves the writes alone')

console.log(`\n${passed} built-in mask groups passed`)
fs.rmSync(root, { recursive: true, force: true })
