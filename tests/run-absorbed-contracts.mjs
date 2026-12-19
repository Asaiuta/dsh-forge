import assert from 'node:assert/strict'
import { test, after } from 'node:test'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { pathToFileURL } from 'node:url'
const root = fs.mkdtempSync(path.join(os.tmpdir(), 'forge-absorbed-'))
process.env.DSH_FORGE_DATA_DIR = path.join(root, 'private')
const { createEditTool, createHistoryTool } = await import('../src/tools-edit.ts')
const { createFileTool } = await import('../src/tools-files.ts')
const { storeFor, readLedgerTail, recordBatch } = await import('../src/ledger.ts')
const { runOperation, queryOperation, operationTool } = await import('../src/operations.ts')
const { defineForgeTool } = await import('../src/host.ts')
const modules = process.env.DSH_FORGE_DSH_MODULES
const { ToolRuntime, ToolExecutionPipeline } = modules
  ? await import(pathToFileURL(path.join(modules, 'dsh-tools/lib/pipeline.js')))
  : await import('@deepseek-ai/dsh-tools')
const runtime = Object.create((ToolExecutionPipeline ?? ToolRuntime).prototype)
runtime.canonicalResults = new WeakMap(); runtime.concludingExecutions = new WeakSet()
function fixture(name) {
  const workspace = path.join(root, name); fs.mkdirSync(workspace)
  const context = id => ({ agent: { id: `agent-${id}`, session: { header: { cwd: workspace, id } } } })
  return { workspace, a: context('alice'), b: context('bob'), file: path.join(workspace, 'code.txt') }
}
async function call(factory, args, exec) {
  const tool = defineForgeTool(factory), context = { ...exec, arguments: args, parent: {}, token: {} }
  const value = await tool.execute(args, context)
  const ptc = runtime.createSuccessResult(context, tool, value)
  const native = runtime.createSuccessResult({ ...context, parent: undefined }, tool, value)
  assert.deepEqual(native.value, ptc.value)
  assert.ok(Buffer.byteLength(JSON.stringify(value)) <= 12288)
  assert.ok(Buffer.byteLength(ptc.content.map(c => c.text ?? '').join('\n')) <= 12288)
  return value
}
after(() => fs.rmSync(root, { recursive: true, force: true }))

test('parallel retries return the original batch and diff without applying twice', async () => {
  const f = fixture('retries'); fs.writeFileSync(f.file, 'a\nb\nc\n')
  const tool = createEditTool({}), args = { path: f.file, steps: [{ find: 'a', replaceWith: 'aa' }, { find: 'c', replaceWith: 'cc' }], match: 'literal', reason: 'batch', receipt: 'diff', operationId: 'edit-1' }
  const [one, two] = await Promise.all([call(tool, args, f.a), call(tool, args, f.a)])
  assert.equal(one.operation.state, 'committed'); assert.equal(two.operation.replayed, true)
  assert.equal(one.batch, two.batch); assert.deepEqual(one.diff, two.diff)
  assert.equal(fs.readFileSync(f.file, 'utf8'), 'aa\nb\ncc\n')
  assert.equal(readLedgerTail(storeFor(f.workspace), 100).length, 1)
  const status = await call(createHistoryTool(), { operationId: 'edit-1' }, f.a)
  assert.deepEqual(status.operation.batches, [one.batch])
  await assert.rejects(call(tool, { ...args, reason: 'different' }, f.a), /different request/)
  await assert.rejects(call(createHistoryTool(), { operationId: 'edit-1' }, f.b), /another session/)
})
test('interrupted committed and unknown operations never execute again', async () => {
  const f = fixture('interrupt'); let attempts = 0
  await assert.rejects(runOperation('interrupted', 'ff_edit', {}, f.a, async () => {
    attempts++; recordBatch(storeFor(f.workspace), { kind: 'edit', actor: 'alice', reason: 'durable commit', nodes: [] }); throw Error('lost reply')
  }), /lost reply/)
  assert.equal(queryOperation('interrupted', f.a).state, 'committed')
  await assert.rejects(runOperation('interrupted', 'ff_edit', {}, f.a, async () => { attempts++ }), /query ff_history/)
  assert.equal(attempts, 1)
  await assert.rejects(runOperation('uncertain', 'ff_edit', {}, f.a, async () => { throw Error('interrupted before outcome') }))
  assert.equal(queryOperation('uncertain', f.a).state, 'unknown')
  const restarted = await import('../src/operations.ts?restart')
  assert.equal(restarted.queryOperation('uncertain', f.a).state, 'unknown')
})
test('file mutations share deduplication without changing read calls', async () => {
  const f = fixture('other-tools')
  const write = { action: 'create', path: f.file, content: 'new\n', reason: 'create', operationId: 'create-file' }
  assert.equal((await call(createFileTool(), write, f.a)).operation.state, 'committed')
  assert.equal((await call(createFileTool(), write, f.a)).operation.replayed, true)
  // Reading left ff_file entirely: the action no longer exists, and the schema
  // refuses it before any operation bookkeeping is reached.
  await assert.rejects(call(createFileTool(), { action: 'read', files: [{ path: f.file }], operationId: 'read' }, f.a), /action.*must be one of|only supported for mutations/)
})
test('oversized augmented receipts stay bounded and all archived evidence remains reachable', async () => {
  const f = fixture('large-receipt'), payload = { data: '中文😀'.repeat(10000) }
  const dummy = operationTool({ name: 'ff_edit', parameters: {}, isConcurrencySafe: () => false, description: 'test',
    output: { schema: { type: 'object', additionalProperties: false, properties: { ok: { type: 'boolean', required: true }, action: { type: 'string', required: true }, payload: { type: 'object', required: true, additionalProperties: true } } }, render: (_, value) => [{ type: 'text', text: JSON.stringify(value) }] },
    execute: async () => ({ ok: true, action: 'update', payload }),
  }, () => true)
  const response = await call(dummy, { operationId: 'large' }, f.a)
  assert.equal(response.receiptComplete, false); assert.ok(response.operationReceiptRef)
  let text = '', cursor, pages = 0
  do {
    const result = await call(createHistoryTool(), { detail: 'receipt', receiptRef: response.operationReceiptRef, ...(cursor ? { cursor } : {}) }, f.a)
    text += result.page.record; cursor = result.page.nextCursor; pages++
  } while (cursor)
  assert.ok(pages > 1); assert.deepEqual(JSON.parse(text).value.payload, payload)
})
