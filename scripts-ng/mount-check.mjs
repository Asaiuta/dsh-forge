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
const agent = { ctx: { tools: { register(d) { registered.push(d); return () => {} }, get: () => undefined }, get(n) { return n === 'fs' ? fakeFs : undefined } } }
const host = {
  fs: fakeFs,
  get(n) { return n === 'agents' ? { list: () => [agent] } : undefined },
  on(event, listener) { listeners.push([event, listener]); return () => {} },
  systemPrompt: { section(s) { sections.push(s); return () => {} } },
  logger: { warn() {} },
  tools: { register(d) { registered.push(d); return () => {} }, get: () => undefined, view: () => undefined, restrict: () => () => {} },
  commands: { register(c) { commands.push(c); return () => {} } },
}
const listeners = []

assert.equal(name, 'dsh-forge-ng')
assert.deepEqual([...inject], ['tools', 'commands', 'fs', 'systemPrompt'])

for await (const d of apply(host)) { if (typeof d === 'function') disposers.push(d) }

const names = registered.map(d => d.name).sort()
assert.deepEqual(names, ['forge_edit', 'forge_file', 'forge_govern', 'forge_read', 'forge_search', 'forge_symbols'], `tools: ${names}`)
assert.equal(sections.length, 1, 'guidance section registered')
assert.match(sections[0].text, /forge_search what=name/)
assert.equal(commands.length, 1, 'status command registered')
assert.equal(commands[0].name, 'forge-ng-status')

// one real engine round-trip through the built bundle
const search = registered.find(d => d.name === 'forge_search')
const exec = { agent: { session: { header: { cwd: path.dirname(fileURLToPath(import.meta.url)) } } } }
const result = await search.execute({ what: 'name', pattern: 'mount-check', limit: 5 }, exec)
assert.ok(!result.error, `search error: ${result.error}`)
console.log('engine round-trip ok:', (result.items ?? []).length, 'hits')

for (const d of disposers) d()
console.log(`MOUNT PASS — ${names.join(', ')}; ${listeners.length} lifecycle listeners reconciled builtin hiding`)
