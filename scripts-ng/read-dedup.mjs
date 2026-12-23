import assert from 'node:assert/strict'
import { test } from 'node:test'
import { ToolRuntime } from '@deepseek-ai/dsh-tools'
import { createReadDedup } from '../src-ng/read-dedup.ts'

const text = body => [{ type: 'text', text: body }]
const revision = 'a'.repeat(64)
const body = `[revision=${revision}]\n` + 'a long source line for the current model to inspect\n'.repeat(40)
const readArgs = (query = 'read("file.ts", limit=40)', extra = {}) => ({ query, ...extra })
const value = (workspace = 'D:/repo') => ({ workspace, snapshot: revision, complete: false, total: 100, nextOffset: 41,
  items: [{ path: 'file.ts', revision, startLine: 1, endLine: 40, total: 100, complete: false, text: body }] })

function fixture() {
  const handlers = new Map(), subscriptions = []
  const host = { on(name, handler, options) {
    handlers.set(name, handler); subscriptions.push({ name, options })
    return () => handlers.delete(name)
  } }
  const dedup = createReadDedup(host)
  const sdk = Object.create(ToolRuntime.prototype)
  sdk.contentFinalizers = new WeakMap()
  let calls = 0
  const definition = { name: 'forge_query', output: { render: (_args, result) => text(result.items[0].text) },
    async execute() { calls++; return value() } }
  const tool = dedup.wrap(definition)
  const agent = { session: { id: 'session-1', surface: { contentGeneration: 0 } } }
  const dispatch = (event, ...args) => handlers.get('internal/dispatch')?.('emit', event, args)
  function invoke({ actor = agent, args = readArgs(), readValue = value(), callId = `call-${++calls}`,
    content = text(readValue.items[0].text), parent, aborted = false, isError = false, definition = tool } = {}) {
    const controller = new AbortController(); if (aborted) controller.abort()
    const exec = { name: 'forge_query', token: Symbol(callId), callId, agent: actor, arguments: args, signal: controller.signal, parent }
    const result = { isError, content, value: readValue }
    sdk.contentFinalizers.set(exec, definition.finalizeContent)
    const final = sdk.applyFinalContent(exec, result)
    assert.strictEqual(final.value, result.value, 'only content is projected; the canonical value keeps its identity')
    dispatch('tools/result', exec, final)
    return { exec, original: result, result: final }
  }
  function publish(read, id = `message-${read.exec.callId}`) {
    const result = { role: 'tool', id, source: { kind: 'tool', callId: read.exec.callId }, toolCallId: read.exec.callId,
      content: read.result.content, isError: read.result.isError }
    dispatch('session/event', read.exec.agent.session, { type: 'tool/result', data: { message: result } })
    return [{ role: 'assistant', id: `model-${read.exec.callId}`, source: { kind: 'model' },
      content: [{ type: 'tool-call', id: read.exec.callId, name: 'forge_query', arguments: JSON.stringify(read.exec.arguments) }] }, result]
  }
  async function request(messages, { sessionId = agent.session.id, mutate, reason = 'tool-calls', fail = false, purpose, signal } = {}) {
    const options = { sessionId, messages, purpose, signal }
    const next = async function* () {
      yield { type: 'text-delta', text: 'next call' }
      mutate?.(options)
      if (fail) throw new Error('provider failed')
      if (reason) yield { type: 'finish', reason: { kind: reason } }
    }
    const stream = handlers.get('llm/stream')
    if (stream) for await (const _chunk of stream(options, next)) { /* consume real middleware completion */ }
  }
  return { dedup, sdk, tool, definition, agent, subscriptions, dispatch, invoke, publish, request }
}

const isCompact = read => read.result.content[0].text.startsWith('[Unchanged read;')

test('exact visible request proof compresses Native content through the real SDK finalizer', async () => {
  const f = fixture()
  assert.deepEqual(f.subscriptions.find(item => item.name === 'internal/dispatch').options, { global: true })
  assert.strictEqual(f.tool.execute, f.definition.execute, 'execution and real I/O path remain untouched')
  const first = f.invoke()
  assert.equal(isCompact(first), false)
  const messages = f.publish(first)
  await f.request(messages)
  const repeated = f.invoke()
  assert.equal(isCompact(repeated), true)
  const short = repeated.result.content[0].text
  assert.ok(short.length < body.length)
  assert.match(short, new RegExp(revision))
  assert.match(short, /"startLine":1/)
  assert.match(short, /"nextOffset":41/)
  assert.match(short, /call-1/)
  assert.match(short, /message-call-1/)
  assert.deepEqual(repeated.result.value, value())
  const incompleteBatch = value(); incompleteBatch.successComplete = false; incompleteBatch.failed = 0
  assert.equal(isCompact(f.invoke({ readValue: incompleteBatch })), true, 'pagination without failed items is eligible')
  f.dedup.dispose()
})

test('read dedup remains active under forced-zero and strict-null placeholder padding', async () => {
  const f = fixture()
  const paddedFirst = f.invoke({ args: readArgs('read("file.ts", limit=40)', { reason: '', teamTaskId: '' }) })
  assert.equal(isCompact(paddedFirst), false)
  const messages = f.publish(paddedFirst)
  await f.request(messages)
  // Another read with empty-string padding, null padding, or sparse args must all hit the same proof.
  assert.equal(isCompact(f.invoke({ args: readArgs('read("file.ts", limit=40)', { reason: '', teamTaskId: '' }) })), true)
  assert.equal(isCompact(f.invoke({ args: readArgs('read("file.ts", limit=40)', { reason: null, teamTaskId: null }) })), true)
  assert.equal(isCompact(f.invoke({ args: readArgs('read("file.ts", limit=40)') })), true)
  // A harmless padded search in between must not invalidate the read proof.
  f.dispatch('tools/result', { agent: f.agent, name: 'forge_query', arguments: { query: 'search("needle")', reason: '', teamTaskId: '' } }, { isError: false })
  assert.equal(isCompact(f.invoke({ args: readArgs('read("file.ts", limit=40)', { reason: '', teamTaskId: '' }) })), true)
  f.dedup.dispose()
})

test('history alone, compaction and missing body restore the full text', async () => {
  const f = fixture(), first = f.invoke(), messages = f.publish(first)
  assert.equal(isCompact(f.invoke()), false, 'publication alone is not provider visibility')
  await f.request(messages)
  const repeat = f.invoke()
  assert.equal(isCompact(repeat), true)
  const shortOnly = f.publish(repeat)
  await f.request(shortOnly)
  assert.equal(isCompact(f.invoke()), false, 'a reference without the original body is not proof')
  await f.request(messages)
  f.agent.session.surface.contentGeneration++
  assert.equal(isCompact(f.invoke()), false)
  f.dedup.dispose()
})

test('cwd, agent, arguments and changed content cannot share a read receipt', async () => {
  const f = fixture(), messages = f.publish(f.invoke())
  await f.request(messages)
  assert.equal(isCompact(f.invoke({ readValue: value('D:/other') })), false)
  assert.equal(isCompact(f.invoke({ actor: { session: { id: 'other', surface: { contentGeneration: 0 } } } })), false)
  assert.equal(isCompact(f.invoke({ args: readArgs('read("file.ts", limit=39)') })), false)
  const changed = value(); changed.items[0].text = body.replace('inspect', 'changed')
  assert.equal(isCompact(f.invoke({ readValue: changed })), false)
  assert.equal(isCompact(f.invoke({ args: { reason: '', query: 'read("file.ts", limit=40)' } })), true, 'key order and empty placeholders are not semantic')
  f.dedup.dispose()
})

test('post-policy replacements, failed reads, PTC and aborted calls never compress', async () => {
  const f = fixture(), messages = f.publish(f.invoke())
  await f.request(messages)
  assert.equal(isCompact(f.invoke({ content: text('policy replacement') })), false)
  assert.equal(isCompact(f.invoke({ isError: true })), false)
  assert.equal(isCompact(f.invoke({ parent: { name: 'run_code' } })), false)
  assert.equal(isCompact(f.invoke({ aborted: true })), false)
  const failed = value(); failed.failed = 1; failed.successComplete = false
  assert.equal(isCompact(f.invoke({ readValue: failed })), false)
  const itemError = value(); itemError.items.push({ path: 'missing', error: { code: 'EIO' } })
  assert.equal(isCompact(f.invoke({ readValue: itemError })), false)
  f.dedup.dispose()
})

test('proof requires unique identities, authentic model call and exact before/after request', async () => {
  const f = fixture(), messages = f.publish(f.invoke())
  const variants = [
    [...messages, messages[1]],
    [messages[0], { ...messages[1], id: 'different' }],
    [{ ...messages[0], source: { kind: 'plugin' } }, messages[1]],
    [{ ...messages[0], content: [{ ...messages[0].content[0], name: 'ops_read_files' }] }, messages[1]],
    [messages[1], messages[0]],
    [messages[0], { ...messages[1], source: { kind: 'tool', callId: 'wrong' } }],
  ]
  for (const variant of variants) {
    await f.request(variant)
    assert.equal(isCompact(f.invoke()), false)
  }
  await f.request(messages.slice(), { mutate: options => { options.messages = [] } })
  assert.equal(isCompact(f.invoke()), false)
  await f.request(messages, { reason: 'length' })
  assert.equal(isCompact(f.invoke()), false)
  await f.request(messages, { signal: AbortSignal.abort() })
  assert.equal(isCompact(f.invoke()), false)
  await f.request(messages, { mutate: () => f.dispatch('tools/result', { agent: f.agent, name: 'forge_query', arguments: { query: 'stageEdit("a.ts", target="x", replace="y")', reason: 'change' } }, { isError: false }) })
  assert.equal(isCompact(f.invoke()), false, 'Query mutations also invalidate the proof epoch')
  await f.request(messages, { mutate: () => f.dispatch('tools/result', { agent: f.agent, name: 'forge_edit' }, { isError: false }) })
  assert.equal(isCompact(f.invoke()), false, 'a mid-request mutation invalidates the proof epoch')
  await assert.rejects(f.request(messages, { fail: true }), /provider failed/)
  assert.equal(isCompact(f.invoke()), false)
  await f.request(messages, { mutate: () => f.dispatch('session/event', f.agent.session, { type: 'sandbox/mode' }) })
  assert.equal(isCompact(f.invoke()), false)
  f.dedup.dispose()
})

test('mutations invalidate only their agent, missing generation and dispose fail open to full content', async () => {
  const f = fixture(), messages = f.publish(f.invoke())
  await f.request(messages)
  const other = { session: { id: 'other', surface: { contentGeneration: 0 } } }
  f.dispatch('tools/result', { agent: other, name: 'forge_edit' }, { isError: false })
  assert.equal(isCompact(f.invoke()), true)
  f.dispatch('tools/result', { agent: f.agent, name: 'forge_edit' }, { isError: false })
  assert.equal(isCompact(f.invoke()), false)
  await f.request(messages)
  assert.equal(isCompact(f.invoke()), true)
  delete f.agent.session.surface.contentGeneration
  assert.equal(isCompact(f.invoke()), false)
  f.agent.session.surface.contentGeneration = 1
  const fresh = f.publish(f.invoke()); await f.request(fresh)
  f.dedup.dispose()
  assert.equal(isCompact(f.invoke()), false)
})

test('final publication and existing finalizers remain authoritative', async () => {
  const f = fixture(), first = f.invoke()
  // Changing the session result body after tools/result invalidates the candidate.
  const changed = { ...first, result: { ...first.result, content: text('policy changed after publication') } }
  f.publish(changed)
  const messages = [{ role: 'assistant', source: { kind: 'model' }, content: [{ type: 'tool-call', id: first.exec.callId,
    name: 'forge_query', arguments: JSON.stringify(first.exec.arguments) }] }, { role: 'tool', id: `message-${first.exec.callId}`,
    source: { kind: 'tool', callId: first.exec.callId }, toolCallId: first.exec.callId, content: text(body) }]
  await f.request(messages)
  assert.equal(isCompact(f.invoke()), false)
  const custom = f.dedup.wrap({ ...f.definition, finalizeContent: () => text('existing finalizer') })
  assert.equal(f.invoke({ definition: custom }).result.content[0].text, 'existing finalizer')
  f.dedup.dispose()
})
