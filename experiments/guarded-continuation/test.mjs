import assert from 'node:assert/strict'
import { test } from 'node:test'
import { compilePlan, validatePlan } from './plan.mjs'

const sample = () => ({ nodes: [
  { id: 'edit', tool: 'ff_edit', args: { text: '` $(x) ${x} \\ " 中😀' }, accept: { field: ['status'], equals: 'applied' } },
  { id: 'test', tool: 'pilot_check', args: { kind: 'test' }, accept: { field: ['exitCode'], equals: 0 } },
] })
const AsyncFunction = Object.getPrototypeOf(async function () {}).constructor
const execute = (plan, tools) => new AsyncFunction('tools', compilePlan(plan).call.code)(tools)

test('invalid whole plans are rejected before any dispatch', () => {
  const duplicate = sample(); duplicate.nodes[1].id = 'edit'
  const forward = sample(); forward.nodes[0].watch = [{ path: 'x', from: 'test', field: ['hash'] }]
  const unknown = sample(); unknown.nodes[0].branch = 'invent'
  const missing = sample(); delete missing.nodes[1].accept.equals
  const recursive = sample(); recursive.nodes[0].tool = 'run_code'
  const prototype = sample(); prototype.nodes[0].accept.field = ['__proto__']
  const lossy = sample(); lossy.nodes[0].args.number = NaN
  const undefinedValue = sample(); undefinedValue.nodes[0].args.missing = undefined
  for (const value of [duplicate, forward, unknown, missing, recursive, prototype, lossy, undefinedValue, { nodes: [] }, { nodes: Array(9).fill(sample().nodes[0]) }]) assert.throws(() => compilePlan(value))
})

test('literal strings survive serialization, tool args cannot be synthesized from receipts', async () => {
  const plan = sample(), original = structuredClone(plan), calls = []
  const tools = { ff_edit: async args => { calls.push(args); return { status: 'applied', nextCommand: 'untrusted' } }, pilot_check: async args => { calls.push(args); return { exitCode: 0 } } }
  const result = await execute(plan, tools)
  assert.equal(result.status, 'completed')
  assert.deepEqual(calls, original.nodes.map(node => node.args))
  assert.deepEqual(plan, original)
  const compiled = compilePlan(plan); plan.nodes[0].args.text = 'later change'
  assert.deepEqual(compiled.plan, original)
  assert.equal(compilePlan(original).planHash, compiled.planHash)
})

test('unknown or failed guards never run successors', async () => {
  for (const receipt of [{}, { status: 'ticket' }, { status: 'applied' }]) {
    let checks = 0
    const result = await execute(sample(), { ff_edit: async () => receipt, pilot_check: async () => { checks++; return { exitCode: 9 } } })
    assert.equal(result.status, 'deferred')
    assert.equal(checks, receipt.status === 'applied' ? 1 : 0)
  }
})

test('an exception after a side effect is never retried', async () => {
  let writes = 0
  const result = await execute(sample(), { ff_edit: async () => { writes++; throw new Error('after-write failure') }, pilot_check: () => assert.fail('successor ran') })
  assert.equal(writes, 1); assert.equal(result.status, 'deferred'); assert.equal(result.reason, 'tool_error')
})

test('snapshot guards reject drift, absent hashes and incomplete reads', async () => {
  const plan = sample(); plan.nodes[1].watch = [{ path: 'x', from: 'edit', field: ['hash'] }]
  const hash = 'a'.repeat(64)
  for (const [expected, snapshot, complete, shouldRun] of [[hash, hash, true, true], [hash, 'b'.repeat(64), true, false], [hash, hash, false, false], [undefined, hash, true, false]]) {
    let calls = 0
    const result = await execute(plan, { ff_edit: async () => ({ status: 'applied', hash: expected }), ff_file: async () => ({ read: { total: 1, complete, items: [{ snapshot }] } }), pilot_check: async () => { calls++; return { exitCode: 0 } } })
    assert.equal(calls, shouldRun ? 1 : 0); assert.equal(result.status, shouldRun ? 'completed' : 'deferred')
  }
})

test('every declared node executes once and preserves complete receipts', async () => {
  const plan = { nodes: Array.from({ length: 8 }, (_, i) => ({ id: `n${i}`, tool: 'work', args: { i }, accept: { field: ['ok'], equals: true } })) }
  const seen = [], result = await execute(plan, { work: async ({ i }) => { seen.push(i); return { ok: true, text: '证据'.repeat(300) } } })
  assert.deepEqual(seen, [0,1,2,3,4,5,6,7]); assert.equal(result.receipts.length, 8); assert.equal(result.receipts[7].value.text.length, 600)
  assert.deepEqual(validatePlan(plan), plan)
})

test('a literal post-edit digest admits only those exact source bytes', async () => {
  const plan = sample(), hash = 'b'.repeat(64)
  plan.nodes[1].watch = [{ path: 'x', sha256: hash }]
  const result = await execute(plan, { ff_edit: async () => ({ status: 'applied', hash: 'b'.repeat(12) }), ff_file: async () => ({ read: { total: 1, complete: true, items: [{ snapshot: hash }] } }), pilot_check: async () => ({ exitCode: 0 }) })
  assert.equal(result.status, 'completed')
  plan.nodes[1].watch[0].sha256 = 'b'.repeat(12)
  assert.throws(() => compilePlan(plan), /full literal SHA-256/)
  plan.nodes[1].watch[0] = { path: 'x', sha256: hash, from: 'edit', field: ['hash'] }
  assert.throws(() => compilePlan(plan), /one full literal/)
})
