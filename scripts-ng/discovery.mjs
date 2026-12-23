import assert from 'node:assert/strict'
import { test } from 'node:test'
import { getEncoding } from 'js-tiktoken'
import { createDiscovery } from '../src-ng/discovery.ts'
import { apply } from '../src-ng/index.ts'
import { createNgGuidance } from '../src-ng/guidance.ts'

test('model guidance batches independent work, bounds output, and fits the prompt budget', () => {
  const dynamic = createNgGuidance(true, true)
  assert.match(dynamic, /forge_query.*search.*groupBy.*top/)
  assert.match(dynamic, /64 files × 100 steps atomically/)
  assert.match(dynamic, /commits need reason/i)
  assert.match(dynamic, /Chain dependent steps with \|/)
  assert.match(dynamic, /set -o pipefail and bound output/)
  const encoding = getEncoding('o200k_base')
  assert.ok(encoding.encode(dynamic).length <= 145, 'dynamic guidance stays within its token budget')

  const fallback = createNgGuidance(false, true)
  for (const text of [dynamic, fallback]) {
    assert.match(text, /batch over parallel calls/i)
    assert.match(text, /Check completeness/)
    assert.match(text, /Check written/)
    assert.doesNotMatch(text, /read\(\[|diff\(",?worktree/, 'batch examples are already in the tool description')
  }
  for (const name of ['forge_file', 'forge_history', 'forge_rollback', 'forge_project']) {
    assert.ok(fallback.includes(name), `${name} is named on the legacy fallback`)
  }
  assert.ok(encoding.encode(fallback).length <= 200, 'legacy guidance stays within its token budget')
  assert.doesNotMatch(createNgGuidance(true, false), /forge_bash/)
})

test('discovery admits selected packs into the calling agent scope and keeps agents isolated', async () => {
  const active = new Set(['forge_file', 'forge_history', 'forge_rollback'])
  const registered = new Map()
  const discovery = createDiscovery((agent, pack, name) => {
    if (!active.has(name)) return false
    const names = registered.get(agent) ?? new Set()
    registered.set(agent, names)
    names.add(name)
    return true
  })
  for (const [pack, name] of [
    ['file_ops', 'forge_file'], ['governance', 'forge_history'],
    ['governance', 'forge_rollback'],
  ]) discovery.declare(pack, name)

  const first = {}, second = {}
  const loaded = await discovery.tool.execute({ packs: ['governance', 'governance'] }, { agent: first })
  assert.deepEqual(loaded, { tools: ['forge_history', 'forge_rollback'] })
  assert.deepEqual([...registered.get(first)], ['forge_history', 'forge_rollback'])
  assert.equal(discovery.isEnabled(first, 'governance'), true)
  assert.equal(discovery.isEnabled(first, 'file_ops'), false)
  assert.equal(registered.has(second), false, 'another agent receives no tools')

  active.delete('forge_rollback')
  const partial = await discovery.tool.execute({ packs: ['governance'] }, { agent: second })
  assert.deepEqual(partial, { tools: ['forge_history'] })
  assert.deepEqual([...registered.get(second)], ['forge_history'])
  assert.equal(discovery.isEnabled(second, 'governance'), true)
  discovery.forget(first)
  assert.equal(discovery.isEnabled(first, 'governance'), false)
  assert.equal(discovery.isEnabled(second, 'governance'), true)
})

test('discovery reports failed activation as unavailable and leaves the pack disabled', async () => {
  const discovery = createDiscovery(() => false)
  discovery.declare('file_ops', 'forge_file')
  const agent = {}
  assert.deepEqual(await discovery.tool.execute({ packs: ['file_ops'] }, { agent }), { tools: [] })
  assert.equal(discovery.isEnabled(agent, 'file_ops'), false)
})

test('apply defers optional packs and registers them into the calling agent scope only', async () => {
  const commands = []
  const globalTools = new Map(), perAgent = new Map(), listeners = new Map(), agents = []
  const visibleFor = agent => {
    const map = new Map(globalTools)
    for (const [name, definition] of perAgent.get(agent) ?? []) map.set(name, definition)
    return map
  }
  const scoped = agent => ({
    register(definition) {
      const map = perAgent.get(agent) ?? new Map()
      perAgent.set(agent, map)
      map.set(definition.name, definition)
      return () => map.delete(definition.name)
    },
    restrict() { return () => {} },
  })
  const tools = {
    register(definition) { globalTools.set(definition.name, definition); return () => globalTools.delete(definition.name) },
    visible: visibleFor,
    names: agent => ({ restrictable: new Set(globalTools.keys()), known: new Set([...globalTools.keys(), ...perAgent.get(agent)?.keys() ?? []]) }),
    restrict: () => () => {},
  }
  const host = {
    tools,
    on(event, listener) {
      listeners.set(event, listener)
      return () => listeners.delete(event)
    },
    get: name => name === 'agents' ? { list: () => agents } : undefined,
    systemPrompt: { section: () => () => {} },
    commands: { register: definition => { commands.push(definition); return () => {} } },
    logger: { warn() {} },
  }
  const makeAgent = id => {
    const agent = { id, session: { header: { id, cwd: process.cwd() } }, ctx: { get: name => name === 'tools' ? scoped(agent) : undefined } }
    agents.push(agent)
    return agent
  }
  const first = makeAgent('first'), second = makeAgent('second')
  const disposers = []
  for await (const dispose of apply(host, { hideBuiltinTools: false, preferForgeTools: false, deduplicateReads: false,
    statusCommand: true, bashPath: 'D:/nonexistent-for-test/bash.exe' })) {
    if (typeof dispose === 'function') disposers.push(dispose)
  }
  assert.ok(globalTools.has('forge_discover'))
  const status = await commands[0].handler()
  assert.match(status.text, new RegExp('常驻工具：' + globalTools.size + '（' + [...globalTools.keys()].join(' / ') + '）'))
  assert.match(status.text, /可发现工具：5（forge_resolve \/ forge_file \/ forge_history \/ forge_rollback \/ forge_project）/)
  for (const name of ['forge_query', 'forge_edit']) assert.ok(globalTools.has(name))
  assert.ok(!globalTools.has('forge_resolve'))
  for (const retired of ['forge_search','forge_symbols','forge_read','forge_read_document','forge_trace','forge_replace','forge_edit_choice','forge_edit_symbol','forge_edit_lines']) {
    assert.ok(!globalTools.has(retired), retired + ' must not consume a resident schema')
  }
  for (const name of ['forge_file', 'forge_history', 'forge_rollback', 'forge_project']) {
    assert.equal(globalTools.has(name), false, `${name} stays out of the global surface`)
    assert.equal(visibleFor(first).has(name), false, `${name} is not visible before discovery`)
  }

  const discover = globalTools.get('forge_discover')
  const exec = { cwd: process.cwd(), agent: first, signal: new AbortController().signal }
  const loaded = await discover.execute({ packs: ['file_ops'] }, exec)
  assert.deepEqual(loaded, { tools: ['forge_file'] })
  assert.deepEqual([...perAgent.get(first).keys()].sort(), ['forge_file'])
  assert.equal(visibleFor(first).has('forge_file'), true)
  assert.equal(visibleFor(second).has('forge_file'), false, 'another agent receives none of the discovered tools')
  assert.equal(visibleFor(first).has('forge_history'), false, 'unrequested packs stay closed')

  assert.deepEqual(await discover.execute({ packs: ['project'] }, exec), { tools: ['forge_project'] })
  assert.equal(visibleFor(first).has('forge_project'), true)
  assert.equal(visibleFor(second).has('forge_project'), false)
  assert.deepEqual(await discover.execute({ packs: ['resolve'] }, exec), { tools: ['forge_resolve'] })
  assert.equal(visibleFor(second).has('forge_resolve'), false)
  const dispatch = listeners.get('internal/dispatch')
  await discover.execute({ packs: ['file_ops'] }, { ...exec, agent: second })
  dispatch('emit', 'session/event', [first.session, { type: 'step/end' }])
  assert.equal(visibleFor(first).has('forge_file'), true)
  dispatch('emit', 'session/event', [first.session, { type: 'turn/end' }])
  assert.equal(perAgent.get(first).size, 0)
  assert.equal(visibleFor(first).has('forge_edit'), true)
  assert.equal(visibleFor(second).has('forge_file'), true)
  assert.deepEqual(await discover.execute({ packs: ['file_ops'] }, exec), loaded)
  assert.equal(visibleFor(first).has('forge_file'), true)
  listeners.get('internal/dispatch')?.('emit', 'agent/disposed', [{ agent: first }])
  assert.equal(perAgent.get(first).size, 0, 'agent disposal releases its discovered tools')
  assert.equal(visibleFor(first).has('forge_file'), false)
  for (const dispose of disposers.reverse()) dispose()
  assert.equal(globalTools.has('forge_discover'), false)
  assert.equal(perAgent.get(second).size, 0)
})

test('discovery rejects missing agent, empty packs, and aborted calls', async () => {
  const discovery = createDiscovery(() => true)
  await assert.rejects(discovery.tool.execute({ packs: ['file_ops'] }, undefined), /active DSH agent/)
  await assert.rejects(discovery.tool.execute({ packs: [] }, { agent: {} }), /Select at least one pack/)
  const controller = new AbortController()
  controller.abort()
  await assert.rejects(discovery.tool.execute({ packs: ['file_ops'] }, { agent: {}, signal: controller.signal }), { name: 'AbortError' })
})
