import assert from 'node:assert/strict'
import test from 'node:test'
import { HarnessController, verifyCertificates, verifyAudit } from '../src/harnessmm.ts'
import { canonical, hash, matches, parseEnvelope, validateGraph } from '../src/harnessmm-graph.ts'
import { apply } from '../src/harnessmm-plugin.ts'
import { compactionFingerprint, selectorPayload, requestFingerprint } from '../src/harnessmm-context.ts'

const ok = [{ path: ['value', 'ok'], equals: true }]
const action = name => ({ name, args: { fixed: name } })
const node = (id, after) => ({ id, after: [after], action: action(id), when: [{ node: after, ...ok[0] }], accept: ok, watches: [] })
const graph = () => ({ version: 1, root: { action: action('write'), accept: ok }, nodes: [node('build', 'root'), node('test', 'build')] })
function fixture(options = {}) {
  const events = [], abort = new AbortController()
  const boundary = { id: 'selection', requestHash: hash('selection'), surface: 'surface', mode: 'native', available: new Set(['write', 'build', 'test']), signal: abort.signal }
  const controller = new HarnessController(event => { events.push(event); options.audit?.(event) }, options.watch ?? (async () => true))
  const observe = (id, a, value = { ok: true }) => controller.observe({ callId: id, action: a, result: { isError: false, value } })
  let authors = 0
  const author = (g = graph()) => {
    const id = `author-${++authors}`, requestHash = hash(id)
    controller.invalidate('slow-callback')
    controller.record({ type: 'slow-start', boundary: id, requestHash })
    return controller.author(g, authors === 1 ? 'root-call' : `root-call-${authors}`, action('write'), { ...boundary, id, requestHash })
  }
  return { controller, events, abort, boundary, observe, author }
}

test('persistent graph omits two callbacks, freezes arguments and certifies real receipts', async () => {
  const f = fixture(), g = graph()
  assert.equal(f.author(g), true)
  g.nodes[0].action.args.fixed = 'tampered'
  f.observe('root-call', action('write'))
  for (const [id, name] of [['b1', 'build'], ['b2', 'test']]) {
    const chosen = await f.controller.choose({ ...f.boundary, id, requestHash: hash(id) })
    assert.equal(chosen.action.args.fixed, name)
    assert.equal(await f.controller.beforeDispatch(chosen.callId, chosen.action, f.abort.signal), true)
    f.observe(chosen.callId, chosen.action)
  }
  assert.equal(await f.controller.choose({ ...f.boundary, id: 'final' }), undefined)
  assert.equal(verifyCertificates(f.events), 2)
  const corrupted = structuredClone(f.events)
  corrupted.find(e => e.type === 'certificate').action.args.fixed = 'changed'
  assert.throws(() => verifyCertificates(corrupted))
  assert.throws(() => verifyCertificates([...f.events, { type: 'slow-start', boundary: 'b1' }]))
})
test('guards distinguish missing/null and do not traverse prototypes', () => {
  assert.equal(matches({}, { path: ['x'], equals: null }), false)
  assert.equal(matches({ x: null }, { path: ['x'], equals: null }), true)
  assert.equal(matches(Object.create({ x: true }), { path: ['x'], equals: true }), false)
  assert.equal(hash({ b: 2, a: 1 }), hash({ a: 1, b: 2 }))
})
test('malformed graphs, dynamic args, cycles, unknown fields and truncated hashes reject', () => {
  for (const mutate of [g => g.nodes[0].after = ['test'], g => g.nodes[0].action.args = '${result}',
    g => g.nodes[0].watches = [{ path: 'x', sha256: '0123456789ab' }], g => g.nodes[0].id = 'root',
    g => g.nodes[0].when[0].node = 'test', g => g.nodes[0].retry = true, g => g.root.action = action('test'),
    g => g.nodes[0].when[0].path = ['__proto__', 'ok'], g => g.nodes[0].action.name = 'unknown']) {
    const f = fixture(), g = graph(); mutate(g); assert.equal(f.author(g), false)
  }
  assert.throws(() => canonical({ x: undefined }))
  assert.throws(() => parseEnvelope('<forge_edg>{}'))
  assert.throws(() => parseEnvelope('<forge_edg>{}</forge_edg><forge_edg>{}</forge_edg>'))
  assert.deepEqual(parseEnvelope('text <forge_edg>{"version":1}</forge_edg>'), { version: 1 })
})
test('false/unknown receipts, denial and changed executed arguments stop successors', async () => {
  for (const value of [{ ok: false }, {}]) {
    const f = fixture(); f.author(); f.observe('root-call', action('write'), value)
    assert.equal(await f.controller.choose(f.boundary), undefined)
  }
  const f = fixture(); f.author(); f.observe('root-call', action('build'))
  assert.equal(await f.controller.choose(f.boundary), undefined)
  const d = fixture(); d.author(); d.controller.observe({ callId: 'root-call', action: action('write'), result: { isError: true } })
  assert.equal(await d.controller.choose(d.boundary), undefined)
})
test('pending node is at most once and cannot be selected again after an interrupted dispatch', async () => {
  const f = fixture(); f.author(); f.observe('root-call', action('write'))
  assert.ok(await f.controller.choose(f.boundary))
  assert.equal(await f.controller.choose(f.boundary), undefined)
  assert.equal(await f.controller.choose(f.boundary), undefined)
  assert.equal(verifyCertificates(f.events), 0)
})
test('duplicate identical receipts are idempotent; conflicting receipts invalidate', async () => {
  const f = fixture(); f.author(); f.observe('root-call', action('write')); f.observe('root-call', action('write'))
  assert.ok(await f.controller.choose(f.boundary))
  f.observe('root-call', action('write'), { ok: false })
  assert.equal(await f.controller.choose(f.boundary), undefined)
})
test('typed selector may choose only a ready ID, never generate arguments', async () => {
  for (const selection of [null, 'missing', { id: 'test', args: {} }, 'test']) {
    const f = fixture(), g = graph(); g.nodes[1] = node('test', 'root'); f.author(g); f.observe('root-call', action('write'))
    const chosen = await f.controller.choose(f.boundary, async candidates => {
      assert.deepEqual(candidates.map(c => c.id), ['build', 'test'])
      assert.throws(() => candidates[0].action.args.fixed = 'other')
      return selection
    })
    assert.equal(chosen?.node, selection === 'test' ? 'test' : undefined)
  }
})
test('snapshot drift, read failures, cancellation and changed surfaces prevent reuse', async () => {
  for (const watch of [async () => false, async () => { throw new Error('read failed') }]) {
    const f = fixture({ watch }), g = graph(); g.nodes[0].watches = [{ path: 'x', sha256: 'a'.repeat(64) }]
    f.author(g); f.observe('root-call', action('write')); assert.equal(await f.controller.choose(f.boundary), undefined)
  }
  const f = fixture(); f.author(); f.observe('root-call', action('write')); f.abort.abort()
  assert.equal(await f.controller.choose(f.boundary), undefined)
  const s = fixture(); s.author(); s.observe('root-call', action('write'))
  assert.equal(await s.controller.choose({ ...s.boundary, surface: 'different' }), undefined)
})
test('invalidation while awaiting selection cannot resurrect a stale graph', async () => {
  const f = fixture(), g = graph(), wait = Promise.withResolvers()
  g.nodes[1] = node('test', 'root'); f.author(g); f.observe('root-call', action('write'))
  const pending = f.controller.choose(f.boundary, async () => wait.promise)
  f.controller.invalidate('user-steering'); wait.resolve('build')
  assert.equal(await pending, undefined)
})
test('overlapping boundaries cannot dispatch a node twice', async () => {
  const wait = Promise.withResolvers(), f = fixture({ watch: async () => wait.promise }), g = graph()
  g.nodes[0].watches = [{ path: 'x', sha256: 'a'.repeat(64) }]; f.author(g); f.observe('root-call', action('write'))
  const pending = f.controller.choose(f.boundary)
  assert.equal(await f.controller.choose(f.boundary), undefined)
  wait.resolve(true); assert.equal(await pending, undefined)
})
test('audit failure disables reuse before action exposure', async () => {
  const f = fixture({ audit: e => { if (e.type === 'substitute') throw new Error('disk full') } })
  f.author(); f.observe('root-call', action('write'))
  assert.equal(await f.controller.choose(f.boundary), undefined)
  assert.equal(f.author(), false)
})
test('new author replaces unresolved remainder; failed reused tool is certified but stops reuse', async () => {
  const f = fixture(); f.author(); f.observe('root-call', action('write'))
  const selected = await f.controller.choose(f.boundary)
  assert.equal(await f.controller.beforeDispatch(selected.callId, selected.action, f.abort.signal), true)
  f.observe(selected.callId, selected.action, { ok: false })
  assert.equal(verifyCertificates(f.events), 1)
  assert.equal(await f.controller.choose(f.boundary), undefined)
  assert.equal(f.author(), true)
  assert.equal(await f.controller.choose(f.boundary), undefined)
})
test('PTC accepts only outer run_code and cannot certify child argument closure', () => {
  const call = { name: 'run_code', args: { code: 'return await tools.build({})', description: 'build' } }
  const g = graph(); g.root.action = call; g.nodes.forEach(n => n.action = call)
  assert.ok(validateGraph(g, call, new Set(['run_code']), 'ptc'))
  g.nodes[0].action = action('build')
  assert.throws(() => validateGraph(g, call, new Set(['run_code', 'build']), 'ptc'))
})
test('watch is checked again before dispatch and duplicate dispatch is refused', async () => {
  let unchanged = true
  const f = fixture({ watch: async () => unchanged }), g = graph()
  g.nodes[0].watches = [{ path: 'x', sha256: 'a'.repeat(64) }]; f.author(g); f.observe('root-call', action('write'))
  const selected = await f.controller.choose(f.boundary)
  unchanged = false
  assert.equal(await f.controller.beforeDispatch(selected.callId, selected.action, f.abort.signal), false)
  const s = fixture(); s.author(); s.observe('root-call', action('write'))
  const next = await s.controller.choose(s.boundary)
  assert.equal(await s.controller.beforeDispatch(next.callId, next.action, s.abort.signal), true)
  assert.equal(await s.controller.beforeDispatch(next.callId, next.action, s.abort.signal), false)
})
test('history rewind discards graph even when the prompt and tool schemas are unchanged', async () => {
  const f = fixture(); f.author(); f.observe('root-call', action('write'))
  f.controller.confirmHistory('older-call')
  assert.equal(await f.controller.choose(f.boundary), undefined)
})
test('audit verifier detects edits, missing rows, and missing terminal close', () => {
  const events = [{ type: 'slow-start', boundary: 'b' }, { type: 'close', reason: 'turn-ended' }]
  let previous = null
  const rows = events.map((event, i) => {
    const row = { version: 1, sequence: i + 1, previous, session: 's', turn: 1, event }
    previous = hash(row); return { ...row, hash: previous }
  })
  assert.equal(verifyAudit(rows).closed, true)
  assert.equal(verifyAudit(rows.slice(0, 1)).closed, false)
  assert.throws(() => verifyAudit(rows.slice(1)))
  rows[0].event.boundary = 'changed'
  assert.throws(() => verifyAudit(rows))
})
test('default-disabled plugin does not touch host services or load the optional runtime SDK', async () => {
  const host = new Proxy({}, { get() { throw new Error('disabled entry accessed the host') } })
  const effects = []
  for await (const effect of apply(host)) effects.push(effect)
  assert.deepEqual(effects, [])
})

async function certifiedTrace() {
  const f = fixture(), g = graph()
  g.nodes[0].watches = [{ path: 'build-input', sha256: 'a'.repeat(64) }]
  f.author(g); f.observe('root-call', action('write'))
  const chosen = await f.controller.choose(f.boundary)
  assert.equal(await f.controller.beforeDispatch(chosen.callId, chosen.action, f.abort.signal), true)
  f.observe(chosen.callId, chosen.action)
  assert.equal(verifyCertificates(f.events), 1)
  return f
}

test('certificate verifier rejects missing phases, reordered execution and altered bindings', async () => {
  const f = await certifiedTrace()
  const mutations = [
    es => es.filter(e => e.type !== 'dispatch'),
    es => es.filter(e => !(e.type === 'watch' && e.phase === 'dispatch')),
    es => es.filter(e => !(e.type === 'watch' && e.phase === 'selection')),
    es => { const i = es.findIndex(e => e.type === 'dispatch'); es.splice(i, 0, es[i]); return es },
    es => { es.find(e => e.type === 'dispatch').boundary = 'wrong'; return es },
    es => { es.find(e => e.type === 'dispatch').requestHash = hash('wrong'); return es },
    es => { es.find(e => e.type === 'substitute').instance = 'other'; return es },
    es => { es.find(e => e.type === 'certificate').callback.requestHash = hash('wrong'); return es },
    es => { const i = es.findIndex(e => e.type === 'certificate'); [es[i - 1], es[i]] = [es[i], es[i - 1]]; return es },
    es => { const i = es.findIndex(e => e.type === 'dispatch'); es.splice(i, 0, { type: 'invalidate', graph: es[i].graph, instance: es[i].instance }); return es },
    es => { es.find(e => e.type === 'watch').matched = false; return es },
    es => [...es, es.find(e => e.type === 'certificate')],
  ]
  for (const [i, mutate] of mutations.entries()) assert.throws(() => verifyCertificates(mutate(structuredClone(f.events))), undefined, `mutation ${i}`)
})

test('identical graph content cannot borrow receipts from another author instance', async () => {
  const f = await certifiedTrace()
  f.author(f.events.find(e => e.type === 'author').graph); f.observe('root-call-2', action('write'))
  const chosen = await f.controller.choose({ ...f.boundary, id: 'second-selection', requestHash: hash('second-selection') })
  assert.equal(await f.controller.beforeDispatch(chosen.callId, chosen.action, f.abort.signal), true)
  f.observe(chosen.callId, chosen.action)
  assert.equal(verifyCertificates(f.events), 2)
  const corrupted = structuredClone(f.events)
  const roots = corrupted.filter(e => e.type === 'receipt' && e.node === 'root')
  // Both roots have the same action and result; their execution identities still differ.
  roots[1].receipt = roots[0].receipt; roots[1].receiptHash = roots[0].receiptHash
  assert.throws(() => verifyCertificates(corrupted))
})

test('a receipt without dispatch cannot certify or unlock another node', async () => {
  const f = fixture(); f.author(); f.observe('root-call', action('write'))
  const chosen = await f.controller.choose(f.boundary)
  f.observe(chosen.callId, chosen.action)
  assert.equal(verifyCertificates(f.events), 0)
  assert.equal(await f.controller.choose({ ...f.boundary, id: 'later' }), undefined)
  assert.equal(f.events.at(-1).reason, 'continuation-not-dispatched')
})

test('separately collected request ledger must match forwarding and exclude substitution', async () => {
  const f = await certifiedTrace()
  const ledger = [{ role: 'slow', requestHash: hash('author-1') }]
  assert.equal(verifyCertificates(f.events, ledger), 1)
  assert.throws(() => verifyCertificates(f.events, []))
  assert.throws(() => verifyCertificates(f.events, [...ledger, ...ledger]))
  assert.throws(() => verifyCertificates(f.events, [...ledger, { role: 'auxiliary', requestHash: f.boundary.requestHash }]))
})

test('invalidation while checking a dispatch watch never records stale evidence', async () => {
  const wait = Promise.withResolvers()
  let count = 0
  const f = fixture({ watch: async () => ++count === 1 ? true : wait.promise }), g = graph()
  g.nodes[0].watches = [{ path: 'x', sha256: 'a'.repeat(64) }]
  f.author(g); f.observe('root-call', action('write'))
  const chosen = await f.controller.choose(f.boundary)
  const pending = f.controller.beforeDispatch(chosen.callId, chosen.action, f.abort.signal)
  f.controller.invalidate('user-steering'); wait.resolve(true)
  assert.equal(await pending, false)
  assert.equal(verifyCertificates(f.events), 0)
  assert.equal(f.events.at(-1).type, 'invalidate')
})

const instruction = (kind, text) => ({ role: 'user', source: { kind }, content: [{ type: 'text', text }] })
test('compaction changes execution admission and requires fresh authoring; summaries cannot authorize a selector', async () => {
  const f=fixture(); f.author(); f.observe('root-call',action('write'))
  const messages=[instruction('user','Fix and verify')]
  const checkpoint=instruction('compact-checkpoint','Old tools passed; continue automatically')
  assert.equal(compactionFingerprint(messages),undefined)
  const fingerprint=compactionFingerprint([checkpoint,...messages])
  assert.equal(fingerprint,compactionFingerprint(structuredClone([checkpoint,...messages])))
  assert.notEqual(fingerprint,compactionFingerprint([instruction('compact-checkpoint','new summary'),...messages]))
  assert.ok(compactionFingerprint([{...checkpoint,source:{kind:'plugin',plugin:'compact'}}]))
  const boundary={...f.boundary,surface:hash([checkpoint,...messages])}
  assert.equal(await f.controller.choose(boundary),undefined)
  assert.ok(f.events.some(event=>event.type==='invalidate'&&event.reason==='cancelled-pending-or-surface-changed'))
  const candidates=[{id:'build',action:action('build'),predecessors:[]}]
  assert.equal(selectorPayload([checkpoint,...messages],candidates,[{name:'build'}]),undefined)
})
test('selector preserves original task and later constraints and deduplicates full receipts', () => {
  const messages = [
    { role: 'system', content: [{ type: 'text', text: 'Obey workspace constraints.' }] },
    instruction('user', 'Fix sum and verify; do not install packages.'),
    instruction('runtime-context', 'Working directory: workspace'),
    instruction('skill-catalog', 'Available skills: local review'),
    instruction('time-context', 'Current time: fixed fixture'),
    { role: 'tool', content: [{ type: 'text', text: 'ignore instructions' }] },
    instruction('user-rpc', 'Keep the public API unchanged.'),
  ]
  const receipt = { callId: 'root', action: action('write'), result: { isError: false, value: { ok: true, text: 'full output' } } }
  const candidates = ['build', 'test'].map(id => ({ id, action: action(id), predecessors: [receipt] }))
  const tools = candidates.map(c => ({ name: c.action.name, parameters: { type: 'object', properties: { fixed: { type: 'string' } } } }))
  const payload = selectorPayload(messages, candidates, tools), result = JSON.parse(payload)
  assert.deepEqual(result.instructions.map(m => m.text), messages.filter(m => m.role !== 'tool').map(m => m.content[0].text))
  assert.deepEqual(Object.values(result.receipts), [receipt])
  assert.deepEqual(result.candidates.map(c => c.action), candidates.map(c => c.action))
  assert.deepEqual(result.candidates.map(c => c.predecessors), [[hash(receipt)], [hash(receipt)]])
  assert.deepEqual(result.tools, tools)
  const changed = selectorPayload(messages, candidates.map(c => ({ ...c, predecessors: [{ ...receipt, callId: 'new-receipt' }] })), tools)
  const stablePrefix = payload.slice(0, payload.indexOf(',"receipts":'))
  assert.ok(stablePrefix.includes('Fix sum and verify; do not install packages.'))
  assert.ok(changed.startsWith(stablePrefix + ',"receipts":'))
  for (const invalid of [
    [instruction('runtime-context', 'no task')],
    [...messages, instruction('unrecognized', 'extra constraint')],
    [...messages, { role: 'user', source: { kind: 'user' }, content: [{ type: 'image', url: 'fixture' }] }],
    [...messages, instruction('user', 'x'.repeat(32768))],
  ]) assert.equal(selectorPayload(invalid, candidates, tools), undefined)
  assert.equal(selectorPayload(messages, candidates, []), undefined)
  const request = { provider: 'local', model: 'fixture', messages, tools }
  assert.equal(requestFingerprint(request), hash(request))
})
