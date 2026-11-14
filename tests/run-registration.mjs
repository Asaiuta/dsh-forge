import assert from 'node:assert/strict'
import { createRequire } from 'node:module'

const require = createRequire(import.meta.url)
const { Context } = require('@deepseek-ai/cordis')
const { apply, Config } = await import('../lib/index.js')
const { resolveConfig } = await import('../lib/config.js')
const { planRegistration } = await import('../lib/registration.js')
const { createGrepTool, createFindTool } = await import('../lib/tools.js')
const { FinderPool } = await import('../lib/core.js')

let passed = 0
const ok = (label) => console.log(`ok ${++passed} - ${label}`)

assert.deepEqual(resolveConfig(), { surface: 'retrieval', hideBuiltinTools: true })
assert.deepEqual(resolveConfig({}), { surface: 'retrieval', hideBuiltinTools: true })
assert.deepEqual(resolveConfig({ surface: 'full', hideBuiltinTools: false }), { surface: 'full', hideBuiltinTools: false })
// The retired key is refused by name: a deployment that still sets it would
// otherwise believe it had configured something.
assert.throws(() => resolveConfig({ hideBuiltinWrites: true }), /config\.hideBuiltinTools/u)
assert.throws(() => resolveConfig({ hideBuiltinTools: 'true' }), /boolean/)
assert.throws(() => resolveConfig('full'), /mapping/)
assert.throws(() => resolveConfig({ surface: 'all' }), /surface/)
for (const config of [{}, { surface: 'retrieval' }, { surface: 'full' }]) {
  assert.equal(Config['~standard'].validate(config).issues, undefined)
}
ok('surface defaults to retrieval and validates retrieval/full')

const rows = [
  { forge: 'ff_read', surface: 'retrieval' },
  { forge: 'ff_glob', surface: 'retrieval' },
  { forge: 'ff_find', surface: 'retrieval' },
  { forge: 'ff_grep', surface: 'retrieval' },
  { forge: 'ff_symbols', surface: 'retrieval' },
  { forge: 'ff_edit', surface: 'full' },
  { forge: 'ff_project', surface: 'full' },
]
assert.deepEqual(planRegistration(resolveConfig(), rows).map((row) => row.forge), ['ff_read', 'ff_glob', 'ff_find', 'ff_grep', 'ff_symbols'])
assert.deepEqual(planRegistration(resolveConfig({ surface: 'full' }), rows).map((row) => row.forge), rows.map((row) => row.forge))
ok('retrieval and full register their declared rows')

const pool = new FinderPool()
const grep = createGrepTool(pool)
const find = createFindTool(pool)
// mode is ff_grep's own now (fuzzy/plain/regex); what stays out is anything that
// only ever belonged to another tool.
assert.deepEqual(grep.parameters.mode.enum, ['fuzzy', 'plain', 'regex'])
assert.ok(!('enclosing' in grep.parameters) && !('timeBudgetMs' in grep.parameters))
assert.ok(!('mode' in find.parameters) && !('page' in find.parameters))
pool.disposeAll()
ok('retrieval schemas cover what the built-ins did, and nothing that belongs elsewhere')

async function mount(config) {
  const ctx = new Context()
  const definitions = []
  const sections = []
  const listeners = []
  ctx.provide('tools', {
    register(definition) { definitions.push(definition); return () => {} },
    get(name) { return definitions.find((definition) => definition.name === name) ?? (name === 'read' ? { name } : undefined) },
  })
  ctx.provide('commands', { register() { return () => {} } })
  ctx.provide('fs', { observeNativeRead() {} })
  ctx.provide('systemPrompt', { section(value) { sections.push(value); return () => {} } })
  const on = ctx.on.bind(ctx)
  ctx.on = (event, listener, ...rest) => { listeners.push(event); return on(event, listener, ...rest) }
  const plugin = ctx.plugin(apply, config)
  await new Promise((resolve) => setImmediate(resolve))
  return { definitions, sections, listeners, plugin }
}

{
  const host = await mount(undefined)
  // The default surface registers the retrieval tools only, and the mask is on by
  // default, so its lifecycle observer is part of the default wiring.
  assert.deepEqual(host.definitions.map((definition) => definition.name), ['ff_read', 'ff_glob', 'ff_find', 'ff_grep', 'ff_symbols'])
  assert.deepEqual(host.listeners, ['tools/execute', 'session/event', 'tools/result', 'internal/dispatch'])
  assert.deepEqual(host.definitions.find((definition) => definition.name === 'ff_find').parameters.properties, {
    pattern: host.definitions.find((definition) => definition.name === 'ff_find').parameters.properties.pattern,
    path: host.definitions.find((definition) => definition.name === 'ff_find').parameters.properties.path,
    limit: host.definitions.find((definition) => definition.name === 'ff_find').parameters.properties.limit,
  })
  const guidance = host.sections[0].text({})
  for (const name of ['ff_read', 'ff_glob', 'ff_find', 'ff_grep', 'ff_symbols']) assert.ok(guidance.includes(name), name)
  assert.ok(!/ff_edit|ff_trace|ff_verify|ff_project/.test(guidance), 'full-only tools stay out of the default prompt')
  host.plugin.dispose()
  ok('default mount registers retrieval only and advertises the same surface')
}

{
  const host = await mount({ surface: 'full' })
  const names = host.definitions.map((definition) => definition.name)
  assert.equal(names.length, 11)
  assert.equal(new Set(names).size, 11, 'SDK registration must not duplicate a public tool')
  assert.deepEqual([...names].sort(), ['ff_read', 'ff_glob', 'ff_find', 'ff_grep', 'ff_symbols', 'ff_edit', 'ff_history', 'ff_rollback', 'ff_file', 'ff_trace', 'ff_project'].sort())
  // `ff_read` is back, deliberately and with a narrower meaning: the 2026-11-01
  // split moved its outline/definitions half to ff_symbols and its body half to
  // the built-in read. This restores the body half under the original name.
  for (const legacy of ['fffind', 'ffgrep', 'fftrace', 'ffedit', 'ffhistory', 'ffrollback', 'ff_verify', 'ff_eval', 'ff_read_many']) {
    assert.ok(!names.includes(legacy), `retired public name must not be registered: ${legacy}`)
  }
  const grepDef = host.definitions.find((definition) => definition.name === 'ff_grep')
  assert.deepEqual(grepDef.parameters.properties.mode.enum, ['fuzzy', 'plain', 'regex'], 'ff_grep answers regex, so the built-in grep can be hidden')
  host.plugin.dispose()
  ok('full mount registers all Forge tools, with the same retrieval semantics')
}

console.log(`\n${passed} registration groups passed`)
