import assert from 'node:assert/strict'
import { existsSync, mkdtempSync, mkdirSync, readFileSync, writeFileSync, rmSync } from 'node:fs'
import os from 'node:os'
import path from 'node:path'

const temp = mkdtempSync(path.join(os.tmpdir(), 'forge-ledger-closure-'))
process.env.DSH_FORGE_DATA_DIR = path.join(temp, 'private')
const ledger = await import('../src/ledger.ts')
const api = await import('../src/ledger-api.ts')
const { createFileTool } = await import('../src/tools-files.ts')
const { createEditTool, createRollbackTool } = await import('../src/tools-edit.ts')
const { createLedgerRollbackService } = await import('../src/ledger-rollback.ts')
const { FinderPool } = await import('../src/core.ts')
const { dshSessionScope } = await import('../src/dsh-identity.ts')

const workspace = path.join(temp, 'work')
mkdirSync(workspace)
const pool = new FinderPool()
const sessionId = 'session-closure'
const agent = { id: 'agent-closure', session: { header: { cwd: workspace, id: sessionId } } }
const scope = dshSessionScope(sessionId, [agent])
const exec = { agent }
const fileTool = createFileTool()
const edit = createEditTool(pool)
const rollback = createRollbackTool(pool)
const last = () => ledger.readLedgerTail(ledger.storeFor(workspace), 1)[0]
let passed = 0
let failed = 0

async function test(name, run) {
  try {
    await run()
    passed++
    console.log('PASS', name)
  } catch (error) {
    failed++
    console.error('FAIL', name, error)
  }
}

try {
  const seed = await fileTool.execute({ action: 'create', path: 'a.txt', content: 'one\n', reason: 'seed' }, exec)
  assert.ok(!seed.error, seed.error)
  const direct = last()

  await test('complete immutable snapshot supports bounded paging, absence and corruption', async () => {
    const text = '\uFEFF' + 'line 😀\r\n'.repeat(12000)
    const store = ledger.storeFor(workspace)
    const blob = ledger.putBlob(store, Buffer.from(text))
    const batch = ledger.recordBatch(store, { kind: 'edit', reason: 'large', actor: 'test', nodes: [{ file: 'large.txt', op: 'create', before: null, after: blob.id, bytes: Buffer.byteLength(text), eol: 'CRLF', bom: true }] })
    let result = ''
    let offset = 0
    do {
      const chunk = api.ledgerNodeSnapshot(workspace, `b${batch.id}:n0`, 'after', offset, 4096)
      assert.equal(chunk.status, 'text')
      assert.equal(chunk.hash, blob.id)
      assert.ok(chunk.text.length <= 4096)
      result += chunk.text
      offset = chunk.nextOffset
    } while (offset !== null)
    assert.equal(result, text)
    assert.equal(api.ledgerNodeSnapshot(workspace, `b${batch.id}:n0`, 'before').status, 'absent')
    assert.throws(() => api.ledgerNodeSnapshot(workspace, `b${batch.id}:n0`, 'nope'), /side/)

    const binary = ledger.putBlob(store, Buffer.from([0, 1, 255]))
    const binaryBatch = ledger.recordBatch(store, { kind: 'edit', reason: 'binary', actor: 'test', nodes: [{ file: 'bin', op: 'create', before: null, after: binary.id, bytes: 3, eol: 'LF', bom: false }] })
    assert.equal(api.ledgerNodeSnapshot(workspace, `b${binaryBatch.id}:n0`, 'after').status, 'binary')
    writeFileSync(path.join(store.blobsDir, `${blob.id}.gz`), 'corrupt')
    assert.equal(api.ledgerNodeSnapshot(workspace, `b${batch.id}:n0`, 'after').status, 'unreadable')
  })

  await test('node before/after restore affects only the selected file', async () => {
    const created = await fileTool.execute({ action: 'create', path: 'restore.txt', content: 'A', reason: 'seed' }, exec)
    assert.ok(!created.error, created.error)
    const changed = await edit.execute({ path: 'restore.txt', find: 'A', replaceWith: 'B', reason: 'second' }, exec)
    assert.ok(!changed.error, changed.error)
    const batch = last()
    writeFileSync(path.join(workspace, 'restore.txt'), 'C')
    writeFileSync(path.join(workspace, 'loose.txt'), 'unrelated')
    const loose = readFileSync(path.join(workspace, 'loose.txt'))
    for (const [version, expected] of [['before', 'A'], ['after', 'B']]) {
      const result = await rollback.execute({ batch: batch.id, node: `b${batch.id}:n0`, version, dryRun: false, reason: 'restore' }, exec)
      assert.ok(!result.error, result.error)
      assert.equal(readFileSync(path.join(workspace, 'restore.txt'), 'utf8'), expected)
      assert.deepEqual(readFileSync(path.join(workspace, 'loose.txt')), loose)
    }
    const invalid = await rollback.execute({ batch: batch.id, version: 'after', reason: 'invalid' }, exec)
    assert.match(invalid.error, /node/)
  })

  await test('restoring creation and deletion snapshots preserves file presence semantics', async () => {
    const created = await fileTool.execute({ action: 'create', path: 'presence.txt', content: 'bytes', reason: 'presence' }, exec)
    let result = await rollback.execute({ batch: created.batch, node: `b${created.batch}:n0`, version: 'before', dryRun: false, reason: 'absent' }, exec)
    assert.ok(!result.error, result.error)
    result = await rollback.execute({ batch: created.batch, node: `b${created.batch}:n0`, version: 'after', dryRun: false, reason: 'recreate' }, exec)
    assert.ok(!result.error, result.error)
    assert.equal(readFileSync(path.join(workspace, 'presence.txt'), 'utf8'), 'bytes')
    const removed = await fileTool.execute({ action: 'remove', path: 'presence.txt', reason: 'remove' }, exec)
    for (const version of ['before', 'after']) {
      result = await rollback.execute({ batch: removed.batch, node: `b${removed.batch}:n0`, version, dryRun: false, reason: version }, exec)
      assert.ok(!result.error, result.error)
    }
    assert.equal(existsSync(path.join(workspace, 'presence.txt')), false)
  })

  await test('GUI after-version restoration binds the preview and rejects drift or token reuse', async () => {
    const service = createLedgerRollbackService({ guard: async execution => ({ ...execution, withNativeWrite: async (_files, run) => run() }) })
    const args = { action: 'preview', workspace, sessionId, selection: { batch: direct.id, node: `b${direct.id}:n0`, version: 'after' }, reason: 'gui version' }
    const preview = await service(args, scope)
    writeFileSync(path.join(workspace, 'a.txt'), 'drift')
    await assert.rejects(service({ action: 'confirm', workspace, sessionId, token: preview.token, reason: args.reason }, scope), /changed/)
    const valid = await service(args, scope)
    const result = await service({ action: 'confirm', workspace, sessionId, token: valid.token, reason: args.reason }, scope)
    assert.equal(result.result.status, 'applied')
    assert.equal(readFileSync(path.join(workspace, 'a.txt'), 'utf8'), 'one\n')
    await assert.rejects(service({ action: 'confirm', workspace, sessionId, token: valid.token, reason: args.reason }, scope), /consumed|expired/)
  })

  console.log(`${passed} passed, ${failed} failed`)
  if (failed) process.exitCode = 1
} finally {
  edit.dispose()
  pool.disposeAll()
  rmSync(temp, { recursive: true, force: true })
}
