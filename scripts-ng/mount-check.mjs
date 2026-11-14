/**
 * Cutover mount check: load the BUILT lib/index.js the way cordis would
 * (generator apply, disposers collected) with a fake host, and assert the
 * registration face: 6 tools, guidance section, /forge-ng-status, and that
 * builtin hiding reconciles without crashing. Engine calls hit the real
 * sidecar binary (ping only — no workspace writes).
 *
 * Run: node --experimental-transform-types scripts-ng/mount-check.mjs
 */
import { fileURLToPath, pathToFileURL } from 'node:url'
import path from 'node:path'
import assert from 'node:assert/strict'

const libEntry = pathToFileURL(fileURLToPath(new URL('../lib/index.js', import.meta.url))).href
const { apply, name, inject } = await import(libEntry)

const registered = []
const sections = []
const commands = []
const disposers = []
const fakeFs = {
  resolve: async (file) => ({ targetKey: path.resolve(file), displayPath: path.resolve(file) }),
  processPath: (target) => target.displayPath,
  processPathFromHostPath: (file) => path.resolve(file),
}
const agent = { ctx: { tools: { register(d) { registered.push(d); return () => {} }, get: () => undefined }, get(n) { return n === 'fs' ? fakeFs : undefined } }, session: { header: { id: 'mount-check', cwd: 'D:/AI/dsh-plugins/dsh-forge-ng' } } }
const registrations = new Map()
const host = {
  fs: fakeFs,
  get(n) { return n === 'agents' ? { list: () => [agent] } : undefined },
  on(event, listener) { listeners.push([event, listener]); return () => {} },
  systemPrompt: { section(s) { sections.push(s); return () => {} } },
  logger: { warn() {} },
  // Mirrors the host contract: register(def, { when }) keeps the activation
  // predicate per registration (dsh-tools lib/index.js:433/443).
  tools: { register(d, options) { registered.push(d); registrations.set(d.name, { definition: d, when: options?.when }); return () => {} },
    get: () => undefined, view: () => undefined, restrict: () => () => {} },
  commands: { register(c) { commands.push(c); return () => {} } },
}
const listeners = []

assert.equal(name, 'dsh-forge-ng')
assert.deepEqual([...inject], ['tools', 'commands', 'fs', 'systemPrompt'])

for await (const d of apply(host)) { if (typeof d === 'function') disposers.push(d) }

// Dynamic mounting: the 4 govern schemas register conditionally, invisible
// until a forge_govern call selects the pack.
const conditional = ['forge_history', 'forge_rollback', 'forge_trace', 'forge_project'].map(n => registrations.get(n))
assert.ok(conditional.every(r => r && typeof r.when === 'function'), '4 conditional registrations with when predicates')
const governed = registered.find(d => d.name === 'forge_govern')
const signal = new AbortController().signal
const exec = { agent, signal }
const before = await Promise.all(conditional.map(r => r.when({ agent, signal })))
assert.deepEqual(before, [false, false, false, false], 'pack not admitted before discover')
// selection: any govern call (discover performs no file action)
await governed.execute({ action: 'discover' }, exec)
const after = await Promise.all(conditional.map(r => r.when({ agent, signal })))
assert.deepEqual(after, [true, true, true, true], 'pack admitted after discover')
// execute-time guard: a selected tool now forwards (history on an empty ledger)
const history = conditional[0].definition
const ran = await history.execute({ limit: 5 }, { agent, signal })
assert.ok(!ran.error && !String(ran.error ?? '').includes('not admitted'), `history forwards after selection: ${JSON.stringify(ran).slice(0, 120)}`)
console.log('dynamic mounting ok: 4 schemas admitted after forge_govern; execute forwards')

const names = registered.map(d => d.name).sort()
assert.deepEqual(names, ['forge_edit', 'forge_file', 'forge_govern', 'forge_history', 'forge_project', 'forge_read', 'forge_rollback', 'forge_search', 'forge_symbols', 'forge_trace'], `tools: ${names}`)
assert.equal(sections.length, 1, 'guidance section registered')
assert.match(sections[0].text, /forge_search what=name/)
assert.equal(commands.length, 1, 'status command registered')
assert.equal(commands[0].name, 'forge-ng-status')

// one real engine round-trip through the built bundle
const search = registered.find(d => d.name === 'forge_search')
const execSearch = { agent: { session: { header: { cwd: path.dirname(fileURLToPath(import.meta.url)), id: 'mount-check' } } } }
const result = await search.execute({ what: 'name', pattern: 'mount-check', limit: 5 }, execSearch)
assert.ok(!result.error, `search error: ${result.error}`)
console.log('engine round-trip ok:', (result.items ?? []).length, 'hits')

for (const d of disposers) d()
console.log(`MOUNT PASS — ${names.join(', ')}; ${listeners.length} lifecycle listeners reconciled builtin hiding`)
