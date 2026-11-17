import assert from 'node:assert/strict'
import path from 'node:path'
import test from 'node:test'
import { AUTHOR_INSTRUCTIONS, installHarness } from '../src/harnessmm-plugin.ts'
import { HarnessController } from '../src/harnessmm.ts'
import { hash, validateGraph } from '../src/harnessmm-graph.ts'

const example = () => JSON.parse(AUTHOR_INSTRUCTIONS.match(/<forge_edg>(\{"version":1,"root":\{"action":\{"name":"forge_edit".*?)<\/forge_edg>/s)[1])
const boundary = signal => ({ id: 'b', requestHash: hash('b'), surface: 'same', mode: 'native', available: new Set(['forge_edit', 'bash']), signal })
class Assembler {
  content = []
  finish = { kind: 'unknown' }
  push(chunk) {
    if (chunk.type === 'block-end') this.content.push(chunk.block)
    if (chunk.type === 'finish') this.finish = chunk.reason
  }
  blocks() { return this.content }
}

function fixture({ missingDirectory = false, graph = example() } = {}) {
  const events = [], listeners = new Map(), abort = new AbortController()
  let cwd = path.resolve('harnessmm-a'), forwarded = 0, executed = 0, resolver
  const service = { async ensure(agent, signal) { signal?.throwIfAborted(); return resolver ? resolver(agent, signal) : cwd } }
  let activeService = missingDirectory ? undefined : service
  const agent = { session: { id: 'runtime-test', header: { cwd: path.resolve('stale-header') } }, ctx: { get: name => name === 'workingDirectory' ? activeService : undefined } }
  const host = {
    on(name, listener) { listeners.set(name, listener); return () => listeners.delete(name) },
    systemPrompt: { section: () => () => {} },
    llm: { stream: () => { throw new Error('selector must not run') } },
  }
  const dispose = installHarness(host, { enabled: true, selector: 'abstain', admissionThresholdTokens: 1024 }, {
    isAgentLoopRequest: () => true, BlockAssembler: Assembler, createUserMessage: x => x,
  }, () => ({ audit: event => events.push(event), close() {} }))
  const rootCall = { type: 'tool-call', id: 'root-call', name: graph.root.action.name, arguments: JSON.stringify(graph.root.action.args) }
  const messages = [{ role: 'user', source: { kind: 'user' }, content: [{ type: 'text', text: 'Apply the known edit, then validate it.' }] }]
  const request = () => ({ provider: 'local', model: 'fixture', sessionId: agent.session.id, signal: abort.signal, tools: [{ name: 'forge_edit' }, { name: 'bash' }], messages: structuredClone(messages) })
  const invoke = async (name, ...args) => listeners.get(name)(...args)
  const stream = async (author = false) => {
    const output = []
    for await (const chunk of listeners.get('llm/stream')(request(), async function* () {
      forwarded++
      if (author) {
        yield { type: 'block-end', index: 0, block: { type: 'text', text: `<forge_edg>${JSON.stringify(graph)}</forge_edg>` } }
        yield { type: 'block-end', index: 1, block: rootCall }
      }
      yield { type: 'finish', reason: { kind: author ? 'tool-calls' : 'stop' } }
    })) output.push(chunk)
    return output.find(chunk => chunk.type === 'block-end' && chunk.block.type === 'tool-call')?.block
  }
  return {
    events, agent, abort, service, dispose, stream,
    counts: () => ({ forwarded, executed }),
    setCwd(value) { cwd = value },
    setResolver(value) { resolver = value },
    replaceService(value) { activeService = value },
    async select() {
      await invoke('agent/pre-step', { agent, turn: 1, step: 1, messages: [], signal: abort.signal }, async () => ({ kind: 'enter' }))
      await stream(true)
      await invoke('tools/result', { agent, callId: rootCall.id, name: rootCall.name, arguments: graph.root.action.args }, { isError: false, value: { status: 'ok' } })
      messages.push({ role: 'tool', toolCallId: rootCall.id, content: [{ type: 'text', text: 'edit committed' }] })
      return stream()
    },
    input() { return invoke('agent/inbox/inserted', { agent }) },
    dispatch(call) {
      return invoke('tools/execute', { agent, callId: call.id, name: call.name, arguments: JSON.parse(call.arguments), signal: abort.signal }, async () => { executed++; return { ok: true } })
    },
  }
}

test('fixed live directory permits continuation without using stale session header', async () => {
  const f = fixture()
  try {
    const call = await f.select()
    assert.match(call.id, /^forge-edg-/)
    assert.deepEqual(await f.dispatch(call), { ok: true })
    assert.deepEqual(f.counts(), { forwarded: 1, executed: 1 })
    assert.equal(f.events.filter(event => event.type === 'dispatch').length, 1)
    await assert.rejects(f.dispatch(call), /expired or changed/)
    assert.equal(f.counts().executed, 1)
  } finally { f.dispose() }
})

test('directory drift after selection rejects dispatch even without file watches', async () => {
  const f = fixture()
  try {
    const call = await f.select()
    f.setCwd(path.resolve('harnessmm-b'))
    await assert.rejects(f.dispatch(call), /expired or changed/)
    assert.equal(f.counts().executed, 0)
    assert.equal(f.events.some(event => event.type === 'dispatch' || event.type === 'certificate'), false)
    assert.ok(f.events.some(event => event.type === 'invalidate' && event.reason === 'environment-changed-before-dispatch'))
    await f.stream()
    assert.equal(f.counts().forwarded, 2)
  } finally { f.dispose() }
})

test('input, abort or service replacement during asynchronous directory recheck cannot dispatch or revive a graph', async () => {
  for (const interrupt of ['input', 'abort', 'service']) {
    const f = fixture(), wait = Promise.withResolvers(), entered = Promise.withResolvers()
    try {
      const call = await f.select()
      f.setResolver(async () => { entered.resolve(); return wait.promise })
      const pending = f.dispatch(call)
      await entered.promise
      if (interrupt === 'input') await f.input()
      else if (interrupt === 'abort') f.abort.abort()
      else f.replaceService({ async ensure() { return path.resolve('harnessmm-b') } })
      wait.resolve(path.resolve('harnessmm-a'))
      await assert.rejects(pending, /expired or changed/)
      assert.equal(f.counts().executed, 0)
      assert.equal(f.events.some(event => event.type === 'dispatch' || event.type === 'certificate'), false)
      await assert.rejects(f.dispatch(call), /expired or changed/)
    } finally { f.dispose() }
  }
})

test('missing directory service defers to normal model instead of binding header cwd', async () => {
  const f = fixture({ missingDirectory: true })
  try {
    assert.equal(await f.select(), undefined)
    assert.deepEqual(f.counts(), { forwarded: 2, executed: 0 })
    assert.equal(f.events.some(event => event.type === 'author'), false)
  } finally { f.dispose() }
})

test('author example guards actual NG commit status and explains intentional partial results', async () => {
  const g = example(), abort = new AbortController(), b = boundary(abort.signal)
  assert.equal(validateGraph(g, g.root.action, b.available, b.mode).root.action.args.reason, 'Fix sum to add both operands')
  assert.ok(g.root.accept.some(c => c.path.join('.') === 'value.status' && c.equals === 'ok'))
  assert.ok(g.nodes[0].when.some(c => c.path.join('.') === 'value.status' && c.equals === 'ok'))
  for (const status of ['ok', 'ticket', 'ambiguous', 'preview', 'applied']) {
    const c = new HarnessController(() => {}, async () => true)
    assert.equal(c.author(g, 'root-call', g.root.action, b), true)
    c.observe({ callId: 'root-call', action: g.root.action, result: { isError: false, value: { status } } })
    assert.equal(Boolean(await c.choose(b)), status === 'ok', status)
  }
  assert.match(AUTHOR_INSTRUCTIONS, /value\.failed:0 and value\.successComplete:true only when/)
  assert.match(AUTHOR_INSTRUCTIONS, /value\.complete:false can simply mean another page/)
  assert.match(AUTHOR_INSTRUCTIONS, /value\.scanComplete:true when.*exhaustive/)
  for (const [checks, value, accepted] of [
    [[{ path: ['value', 'failed'], equals: 0 }, { path: ['value', 'successComplete'], equals: true }], { failed: 1, successComplete: false, complete: true }, false],
    [[{ path: ['value', 'failed'], equals: 0 }], { failed: 0, successComplete: false, complete: false }, true],
    [[{ path: ['value', 'scanComplete'], equals: true }], { scanComplete: false }, false],
    [[{ path: ['value', 'scanComplete'], equals: true }], { scanComplete: true, pageComplete: false, displayTruncated: true }, true],
    [[{ path: ['value', 'status'], equals: 'preview' }], { status: 'preview', dryRun: true, applied: 0 }, true],
  ]) {
    const graph = structuredClone(g), c = new HarnessController(() => {}, async () => true)
    graph.root.accept = checks
    graph.nodes[0].when = checks.map(check => ({ ...check, node: 'root' }))
    c.author(graph, 'root-call', graph.root.action, b)
    c.observe({ callId: 'root-call', action: graph.root.action, result: { isError: false, value } })
    assert.equal(Boolean(await c.choose(b)), accepted)
  }
})
