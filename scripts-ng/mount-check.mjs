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
const baseNames = ['forge_edit', 'forge_query', ...(resolveBashPath() ? ['forge_bash'] : [])]
if (dynamicDiscovery) {
  assert.deepEqual(names, [...baseNames, 'forge_discover'].sort())
  const discover = tools.get('forge_discover', agent)
  const loaded = await discover.execute({ packs: ['file_ops', 'governance', 'project'] }, exec)
  assert.ok(loaded.tools.includes('forge_file'))
  assert.ok(loaded.tools.includes('forge_history'))
  assert.deepEqual(loaded.tools.slice().sort(), ['forge_file','forge_history','forge_project','forge_rollback'])
  assert.ok((await admittedNames()).includes('forge_file'), 'loaded tools are admitted on the next step')
} else {
  const extensions = ['forge_file', 'forge_history', 'forge_project', 'forge_rollback', 'forge_resolve']
  if (resolveBashPath()) extensions.push('forge_bash_output', 'forge_verify')
  assert.deepEqual(names, [...baseNames, ...extensions].sort())
}
const history = await tools.get('forge_history', agent).execute({ batch: 0, limit: null }, exec)
assert.ok(Array.isArray(history.items))
const project = await tools.get('forge_project', agent).execute({ action: 'info' }, exec)
assert.match(project.projectId, /^p-[a-f0-9]{24}$/)
assert.equal(sections.length, 1, 'guidance section registered')
assert.match(sections[0].text, /forge_query batch/)
assert.match(sections[0].text, /Chain dependent steps with \|/)
assert.match(sections[0].text, /commits need reason/i)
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
const query = tools.get('forge_query')
for (const text of [query.description]) {
  assert.ok(text.includes('read(["a.ts:1-30","b.ts#render"])'))
  assert.ok(text.includes('diff("worktree", paths=["a.ts","b.ts"], includePatch=true)'))
}
const batchArgs = { query: 'read(["mount-check.mjs:1-2","discovery.mjs:1-2"])', reason: '', teamTaskId: '' }
assert.equal(query.isConcurrencySafe(batchArgs), true)
const batchResult = await query.execute(batchArgs, exec)
assert.equal(batchResult.successComplete, true)
assert.deepEqual(batchResult.items.map(row => row.path), ['mount-check.mjs', 'discovery.mjs'])
const result = await query.execute({ query: 'files("mount-check.mjs")' }, exec)
assert.ok(!result.error, `query error: ${result.error}`)
assert.ok((result.items ?? []).length > 0, 'Query returns a workspace file')
console.log('engine round-trip ok:', (result.items ?? []).length, 'hits')

if (process.env.DSH_FORGE_TEST_RESPONSES_ADAPTER) {
  const { convertResponsesTools, makeStrictJsonSchema } = await import(pathToFileURL(process.env.DSH_FORGE_TEST_RESPONSES_ADAPTER).href)
  const definitions = [...(typeof tools.visible === 'function' ? tools.visible(agent) : tools.view(agent).visible).values()]
  const strict = convertResponsesTools ? convertResponsesTools(definitions, { strict: true })
    : definitions.map(definition => ({ name: definition.name, strict: true, parameters: makeStrictJsonSchema(definition.parameters) }))
  assert.equal(strict.length, definitions.length)
  function checkObject(schema) {
    assert.equal(schema.additionalProperties, false)
    assert.deepEqual(schema.required, Object.keys(schema.properties))
    for (const field of Object.values(schema.properties)) {
      const member = field.anyOf?.[0] ?? field
      if (member.type === 'object') checkObject(member)
      if (member.items?.type === 'object') checkObject(member.items)
    }
  }
  for (const tool of strict) {
    assert.equal(tool.strict, true)
    checkObject(tool.parameters)
  }
  function fill(schema, given) {
    if (given === undefined) {
      assert.ok(schema.anyOf?.some(s => s.type === 'null'), 'missing required input field')
      return null
    }
    const current = schema.anyOf?.[0] ?? schema
    if (current.type === 'array') return given.map(item => fill(current.items, item))
    if (current.type !== 'object') return given
    return Object.fromEntries(current.required.map(key => [key, fill(current.properties[key], given[key])]))
  }
  function member(schema) {
    return schema.anyOf?.find(value => value.type !== 'null') ?? schema
  }
  function placeholder(schema) {
    const current = member(schema)
    if (current.enum) return current.enum[0]
    if (current.type === 'string') return ''
    if (current.type === 'integer' || current.type === 'number') return 0
    if (current.type === 'boolean') return false
    if (current.type === 'array') return []
    if (current.type === 'object') return padEmpty(current, {})
    return null
  }
  function padEmpty(schema, given) {
    const current = member(schema)
    if (given === undefined) return placeholder(current)
    if (given === null) return null
    if (current.type === 'array') return given.map(item => padEmpty(current.items, item))
    if (current.type !== 'object') return given
    return Object.fromEntries(Object.keys(current.properties ?? {}).map(key =>
      [key, padEmpty(current.properties[key], given[key])]))
  }
  const pad = (name, args) => fill(strict.find(tool => tool.name === name).parameters, args)
  const padTypes = (name, args) => padEmpty(strict.find(tool => tool.name === name).parameters, args)
  const read = await query.execute(pad('forge_query', { query: 'read(["mount-check.mjs:1-2"])' }), exec)
  assert.equal(read.items[0].path, 'mount-check.mjs')
  const search = await query.execute(pad('forge_query', {
    query: 'search(patterns=["mount-check", "strict"], glob="*.mjs", limit=4) | project(path, line)',
  }), exec)
  assert.equal(search.items.length, 4)
  const dry = await tools.get('forge_edit', agent).execute(pad('forge_edit', {
    files: [{ path: 'mount-check.mjs', steps: [{ find: "import assert from 'node:assert/strict'", text: '' }] }],
    dryRun: true,
  }), exec)
  assert.equal(dry.status, 'preview')
  assert.equal(dry.wouldApply, 1)
  const typedRead = await query.execute(padTypes('forge_query', { query: 'read("mount-check.mjs:1-2")' }), exec)
  assert.equal(typedRead.items[0].path, 'mount-check.mjs')
  const typedSearch = await query.execute(padTypes('forge_query', {
    query: 'search("strict", glob="*.mjs", limit=4)',
  }), exec)
  assert.ok(typedSearch.items.length > 0)
  const typedDry = await tools.get('forge_edit', agent).execute(padTypes('forge_edit', {
    files: [{ path: 'mount-check.mjs', steps: [{ find: "import assert from 'node:assert/strict'", text: '' }] }],
    dryRun: true,
  }), exec)
  assert.equal(typedDry.status, 'preview')
  assert.equal(typedDry.wouldApply, 1)
  console.log(`Responses strict conversion, nullable fill and type-placeholder fill passed for ${strict.length} schemas`)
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
