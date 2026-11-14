import assert from 'node:assert/strict'
import { test, after } from 'node:test'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { Readable } from 'node:stream'
const root = fs.mkdtempSync(path.join(os.tmpdir(), 'forge-project-ui-'))
process.env.DSH_FORGE_DATA_DIR = path.join(root, 'private')
const workspace = path.join(root, 'work'); fs.mkdirSync(workspace)
const { createProjectsHandler, createOperationsHandler, createLedgerHandler } = await import('../src/http-plugin.ts')
const { projectAction, getProject, projectOverview } = await import('../src/projects.ts')
const { runOperation, queryOperation, inspectOperation } = await import('../src/operations.ts')
const { recordBatch, storeFor, putBlob } = await import('../src/ledger.ts')
const exec = { agent: { session: { header: { cwd: workspace, id: 'alice' } } } }
const agents = ['alice', 'bob'].map(id => ({ session: { header: { id, cwd: workspace, title: id.toUpperCase() } } }))
const projects = createProjectsHandler(() => agents), operations = createOperationsHandler()
async function request(handler, method, body, query = {}, origin = 'http://localhost') {
  const req = Readable.from(body ? [Buffer.from(JSON.stringify(body))] : [])
  req.method = method; req.url = '/?' + new URLSearchParams({ workspace, ...query })
  req.headers = { host: 'localhost', origin, 'content-type': 'application/json' }
  req.socket = { localAddress: '127.0.0.1', localPort: 80 }
  let status, value
  await handler(req, { writeHead(code) { status = code }, end(body) { value = JSON.parse(body) } })
  return { status, ...value }
}
after(() => fs.rmSync(root, { recursive: true, force: true }))
test('project, file, actor and filtered timeline counts share immutable snapshot deltas', async () => {
  const p = await projectAction({workspace,action:'create',name:'Line statistics'})
  const store=storeFor(workspace), before=Array.from({length:18},(_,i)=>`old ${i}`).join('\n')+'\n'
  const after=before.split('\n').slice(4).join('\n')+Array.from({length:9},(_,i)=>`new ${i}`).join('\n')+'\n'
  const oldHash=putBlob(store,Buffer.from(before)).id,newHash=putBlob(store,Buffer.from(after)).id
  const node={file:'stats.ts',bytes:Buffer.byteLength(before),eol:'LF',bom:false}
  recordBatch(store,{kind:'edit',actor:'alice',reason:'create',attribution:{projectId:p.id},nodes:[{...node,op:'create',before:null,after:oldHash}]})
  recordBatch(store,{kind:'edit',actor:'alice',reason:'update',attribution:{projectId:p.id},nodes:[{...node,op:'update',before:oldHash,after:newHash}]})
  fs.writeFileSync(path.join(workspace,'stats.ts'),'current file has drifted\n')
  const response=await request(projects,'GET',undefined,{projectId:p.id})
  const counts={added:27,deleted:4,unavailable:0}
  assert.deepEqual(response.overview.files,[{file:'stats.ts',count:2,lineChanges:counts}])
  assert.deepEqual(response.overview.actors,[{actor:'alice',batches:2,lineChanges:counts}])
  assert.equal(response.overview.changes,2)
  assert.equal(projectOverview(workspace,p.id).files[0].lineChanges,undefined,'HTTP-only fields must not expand model or report contracts')
  const ledger=createLedgerHandler()
  let list=await request(ledger,'GET',undefined,{projectId:p.id})
  assert.deepEqual(list.summary.lineChanges,counts);assert.equal(list.summary.files,1)
  assert.deepEqual(list.batches[0].lineChanges,{added:9,deleted:4,unavailable:0})
  list=await request(ledger,'GET',undefined,{projectId:p.id,keyword:'update'})
  assert.equal(list.total,1);assert.equal(list.summary.changes,1);assert.deepEqual(list.summary.lineChanges,{added:9,deleted:4,unavailable:0})
  recordBatch(store,{kind:'edit',actor:'bob',reason:'missing snapshot',attribution:{projectId:p.id},nodes:[{...node,op:'update',before:'f'.repeat(64),after:newHash}]})
  list=await request(ledger,'GET',undefined,{projectId:p.id})
  assert.equal(list.summary.lineChanges.unavailable,1);assert.equal(list.summary.lineChanges.added,27)
})
test('panel assignment, handoff, evidence and advance use the shared state machine without impersonating sessions', async () => {
  let p = await projectAction({ workspace, action: 'create', name: 'UI flow' })
  p = await projectAction({ workspace, action: 'task_add', projectId: p.id, revision: p.revision, title: 'First', coordinated: true }, undefined, 'alice')
  const first = p.tasks[0].id
  p = await projectAction({ workspace, action: 'task_add', projectId: p.id, revision: p.revision, title: 'Next', coordinated: true, dependencies: [first] }, undefined, 'alice')
  const next = p.tasks[1].id
  const get = await request(projects, 'GET', undefined, { projectId: p.id })
  assert.deepEqual(get.sessions.map(s => s.id), ['alice', 'bob'])
  const change = async fields => request(projects, 'POST', { workspace, action: 'task_manage', projectId: p.id, revision: p.revision, taskId: first, taskRevision: p.tasks[0].coordination.revision, ...fields })
  assert.equal((await change({ taskAction: 'claim', targetSessionId: 'forged' })).status, 400)
  assert.equal((await change({ taskAction: 'claim' })).status, 400)
  let result = await change({ taskAction: 'claim', targetSessionId: 'alice', operationId: 'ui-claim' }); assert.equal(result.status, 200); p = result.project
  assert.equal(p.tasks[0].coordination.owner, 'alice')
  const old = { workspace, action: 'task_manage', projectId: p.id, revision: p.revision, taskId: first, taskRevision: p.tasks[0].coordination.revision, taskAction: 'handoff', expectedOwner: 'alice', targetSessionId: 'bob', reason: 'handoff', operationId: 'ui-handoff' }
  result = await request(projects, 'POST', old); assert.equal(result.status, 200); p = result.project
  assert.equal(p.tasks[0].coordination.owner, 'bob'); assert.equal(p.tasks[0].coordination.handoff.by, 'forge-projects-http')
  result = await request(projects, 'POST', old); assert.equal(result.project.revision, p.revision, 'HTTP replay must not hand off twice')
  assert.equal((await request(projects, 'POST', { ...old, operationId: undefined })).status, 409)
  await assert.rejects(projectAction({ workspace, action: 'task_update', projectId: p.id, revision: p.revision, taskId: first, taskRevision: p.tasks[0].coordination.revision, title: 'steal' }, undefined, 'alice'), /owned by bob/)
  assert.equal((await change({ taskAction: 'complete' })).status, 400)
  result = await change({ taskAction: 'advance', evidence: { summary: 'Reviewed', check: 'Tests pass' }, nextTaskId: next, nextTaskRevision: p.tasks[1].coordination.revision }); assert.equal(result.status, 200); p = result.project
  assert.equal(p.tasks[0].status, 'done'); assert.equal(p.tasks[0].coordination.evidence.recordedBy, 'forge-projects-http'); assert.equal(p.tasks[1].coordination.owner, 'bob')
  const original = p.revision
  assert.equal((await change({ dependencies: [next] })).status, 400)
  assert.equal(getProject(workspace, p.id).revision, original)
  assert.equal((await request(projects, 'POST', old, {}, 'https://foreign.example')).status, 400)
})
test('operation pages, complete receipts, query-only reads and content-bound cursors', async () => {
  for (let n = 0; n < 28; n++) await runOperation(`page-${n}`, 'ff_edit', { projectId: 'page-project' }, exec, async () => ({ data: n === 0 ? '中文😀'.repeat(10000) : n }))
  const first = await request(operations, 'GET', undefined, { projectId: 'page-project' }); assert.equal(first.items.length, 25); assert.equal(first.total, 28)
  const second = await request(operations, 'GET', undefined, { projectId: 'page-project', cursor: first.nextCursor }); assert.equal(second.items.length, 3)
  assert.equal(new Set([...first.items, ...second.items].map(r => r.id)).size, 28)
  let detail = inspectOperation(workspace, 'page-0'), text = detail.receipt.text
  assert.throws(() => inspectOperation(workspace, 'page-0', detail.receipt.nextOffset), /snapshot changed/)
  assert.throws(() => inspectOperation(workspace, 'page-0', detail.receipt.nextOffset, 'stale'), /snapshot changed/)
  while (!detail.receipt.complete) { detail = inspectOperation(workspace, 'page-0', detail.receipt.nextOffset, detail.receipt.snapshot); text += detail.receipt.text }
  assert.equal(JSON.parse(text).data, '中文😀'.repeat(10000))
  await runOperation('page-new', 'ff_edit', { projectId: 'page-project' }, exec, async () => ({}))
  assert.equal((await request(operations, 'GET', undefined, { projectId: 'page-project', cursor: first.nextCursor })).status, 409)
  assert.equal((await request(operations, 'GET', undefined, { operationId: '../escape' })).status, 400)
})
test('cancel reaches a live operation; committed work remains committed and finished operations refuse cancellation', async () => {
  let started
  const ready = new Promise(resolve => { started = resolve })
  const pending = runOperation('cancel-live', 'ff_edit', {}, exec, async execution => {
    recordBatch(storeFor(workspace), { kind: 'edit', actor: 'alice', reason: 'committed before cancellation', nodes: [] })
    started()
    await new Promise((resolve, reject) => execution.signal.addEventListener('abort', () => reject(execution.signal.reason), { once: true }))
  })
  const rejection = assert.rejects(pending, /取消/)
  await ready
  const before = inspectOperation(workspace, 'cancel-live')
  let detail = await request(operations, 'GET', undefined, { operationId: 'cancel-live' }); assert.equal(detail.operation.cancellable, true)
  assert.equal((await request(operations, 'POST', { workspace, action: 'cancel', operationId: 'cancel-live' }, {}, 'https://foreign.example')).status, 400)
  const cancelled = await request(operations, 'POST', { workspace, action: 'cancel', operationId: 'cancel-live' }); assert.equal(cancelled.status, 200)
  await rejection
  assert.throws(() => inspectOperation(workspace, 'cancel-live', 1, before.receipt.snapshot), /snapshot changed/)
  detail = await request(operations, 'GET', undefined, { operationId: 'cancel-live' }); assert.equal(detail.operation.state, 'committed'); assert.ok(detail.operation.cancelRequestedAt)
  assert.equal(queryOperation('cancel-live', exec).state, 'committed')
  assert.equal((await request(operations, 'POST', { workspace, action: 'cancel', operationId: 'cancel-live' })).status, 400)
})
