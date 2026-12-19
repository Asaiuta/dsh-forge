/**
 * Cutover mount check: load the BUILT lib/index.js the way cordis would
 * (generator apply, disposers collected) with the SDK tool registry and
 * exercise tool visibility, status and native engine calls.
 *
 * Run: node --experimental-transform-types scripts-ng/mount-check.mjs
 */
import { fileURLToPath, pathToFileURL } from 'node:url'
import path from 'node:path'
import assert from 'node:assert/strict'
import { Context } from '@deepseek-ai/cordis'
import { ToolRuntime } from '@deepseek-ai/dsh-tools'
import { resolveBashPath } from '../src-ng/bash-path.ts'

const libEntry = pathToFileURL(fileURLToPath(new URL('../lib/index.js', import.meta.url))).href
const { apply, name, inject } = await import(libEntry)

const sections = []
const commands = []
const disposers = []
const fakeFs = {
  resolve: async (file) => ({ targetKey: path.resolve(file), displayPath: path.resolve(file) }),
  processPath: (target) => target.displayPath,
  processPathFromHostPath: (file) => path.resolve(file),
}
const ctx = new Context()
ctx.provide('systemPrompt', {
  tools() { return () => {} }, section() { return () => {} },
})
const runtime = ctx.plugin(ToolRuntime)
await new Promise(resolve => setImmediate(resolve))
const tools = ctx.get('tools')
const cwd = path.dirname(fileURLToPath(import.meta.url))
const host = {
  fs: fakeFs,
  on(event, listener) { listeners.push([event, listener]); return () => {} },
  systemPrompt: { section(s) { sections.push(s); return () => {} } },
  logger: { warn() {} },
  tools,
  commands: { register(c) { commands.push(c); return () => {} } },
}
const listeners = []

assert.equal(name, 'dsh-forge-ng')
assert.deepEqual([...inject], ['tools', 'commands', 'fs', 'systemPrompt'])

// Pass the no-profile config used by the desktop. New SDKs admit extension
// schemas per step; older SDKs get the same tools statically.
for await (const d of apply(host, { hideBuiltinTools: true, statusCommand: true })) { if (typeof d === 'function') disposers.push(d) }

const dynamicDiscovery = typeof tools.visible === 'function' && typeof tools.names === 'function'
const agent = { id: 'mount-check-agent', session: { header: { id: 'mount-check-session', cwd } } }
const signal = new AbortController().signal
const exec = { cwd, signal, agent }
async function admittedNames(scopeAgent = agent) {
  const visible = typeof tools.visible === 'function' ? tools.visible(scopeAgent) : tools.view(scopeAgent).visible
  return [...visible.keys()].sort()
}
const names = await admittedNames()
const baseNames = ['forge_edit', 'forge_edit_lines', 'forge_edit_choice', 'forge_read', 'forge_replace', 'forge_search', 'forge_symbols', ...(resolveBashPath() ? ['forge_bash'] : [])]
if (dynamicDiscovery) {
  assert.deepEqual(names, [...baseNames, 'forge_discover'].sort())
  const discover = tools.get('forge_discover', agent)
  const loaded = await discover.execute({ packs: ['documents', 'symbol_edit', 'file_ops', 'governance'] }, exec)
  assert.ok(loaded.tools.includes('forge_file'))
  assert.ok(loaded.tools.includes('forge_history'))
  assert.ok(loaded.tools.includes('forge_read_document'))
  assert.ok((await admittedNames()).includes('forge_file'), 'loaded tools are admitted on the next step')
} else {
  const extensions = ['forge_edit_symbol', 'forge_file', 'forge_history', 'forge_read_document', 'forge_rollback', 'forge_trace']
  assert.deepEqual(names, [...baseNames, ...extensions].sort())
}
const history = await tools.get('forge_history', agent).execute({ batch: 0, limit: null }, exec)
assert.ok(Array.isArray(history.items))
assert.equal(sections.length, 1, 'guidance section registered')
assert.match(sections[0].text, /forge_search name\/path\/content/)
assert.match(sections[0].text, /patterns OR for 2-16 literals/)
assert.match(sections[0].text, /batch independent searches\/reads in one response/)
assert.match(sections[0].text, /sequence dependent work/)
assert.match(sections[0].text, /revisions are optional, useful for shared\/delayed edits/)
assert.match(sections[0].text, /bound output/)
assert.equal(sections[0].text.includes('forge_bash'), Boolean(resolveBashPath()))
assert.equal(commands.length, 1, 'status command registered')
assert.equal(commands[0].name, 'forge-ng-status')
// dsh-commands normalizeDefinition contract (host lib/index.js:149-163):
// name regex, non-empty description, function handler, no empty input hint.
assert.match(commands[0].name, /^[a-z][a-z0-9_-]*$/u)
assert.ok(commands[0].description.trim().length > 0, 'description non-empty')
assert.equal(typeof commands[0].handler, 'function')
assert.ok(!('input' in commands[0]) || commands[0].input.hint.trim().length > 0, 'no empty input hint')
// normalizeResult contract (host lib/index.js:184-204): result carries kind.
const statusResult = await commands[0].handler()
assert.equal(statusResult.kind, 'success')
assert.match(statusResult.text, /sidecar: connected/)
console.log('status command ok:', statusResult.text.split('\n')[0])

// one real engine round-trip through the built bundle
const search = tools.get('forge_search')
const result = await search.execute({ what: 'name', pattern: 'mount-check', limit: 5 }, exec)
assert.ok(!result.error, `search error: ${result.error}`)
console.log('engine round-trip ok:', (result.items ?? []).length, 'hits')

if (process.env.DSH_FORGE_TEST_RESPONSES_ADAPTER) {
  const { convertResponsesTools } = await import(pathToFileURL(process.env.DSH_FORGE_TEST_RESPONSES_ADAPTER).href)
  const definitions = [...(typeof tools.visible === 'function' ? tools.visible() : tools.view().visible).values()]
  const strict = convertResponsesTools(definitions, { strict: true })
  assert.equal(strict.length, definitions.length)
  function checkObject(schema) {
    assert.equal(schema.additionalProperties, false)
    assert.deepEqual(schema.required, Object.keys(schema.properties))
    for (const field of Object.values(schema.properties)) {
      const member = field.anyOf?.[0] ?? field
      if (member.items?.type === 'object') checkObject(member.items)
    }
  }
  for (const tool of strict) {
    assert.equal(tool.strict, true)
    checkObject(tool.parameters)
  }
  const read = await tools.get('forge_read').execute({
    path: null, symbol: null, format: null, offset: null, limit: null, cursor: null,
    files: [{ path: 'mount-check.mjs', symbol: null, startLine: null, endLine: null }],
  }, exec)
  assert.equal(read.items[0].path, 'mount-check.mjs')
  console.log(`Responses strict conversion and nested nullable read passed for ${strict.length} schemas`)
}

for (const dispose of disposers.reverse()) dispose()
assert.ok(!tools.get('forge_history'))
const disabled = []
for await (const dispose of apply(host, { hideBuiltinTools: false, governPack: false, statusCommand: false })) {
  if (typeof dispose === 'function') disabled.push(dispose)
}
const defaultNames = await admittedNames()
if (dynamicDiscovery) {
  assert.ok(defaultNames.includes('forge_discover'))
  assert.ok(!defaultNames.includes('forge_file'))
  assert.ok(!defaultNames.includes('forge_history'))
} else {
  assert.ok(defaultNames.includes('forge_file'))
  assert.ok(defaultNames.includes('forge_history'))
}
assert.equal(sections.at(-1).text.includes('forge_discover'), dynamicDiscovery)
assert.equal(sections.at(-1).text.includes('forge_bash'), Boolean(resolveBashPath()))
for (const dispose of disabled.reverse()) dispose()
runtime.dispose()
console.log(`MOUNT PASS — ${names.length} initially admitted tools; dynamic discovery ${dynamicDiscovery ? 'enabled' : 'legacy static fallback'}; ${listeners.length} lifecycle listeners reconciled builtin hiding`)
