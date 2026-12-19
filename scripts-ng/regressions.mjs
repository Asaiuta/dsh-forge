import assert from 'node:assert/strict'
import { test, after } from 'node:test'
import { mkdtempSync, mkdirSync, writeFileSync, readFileSync, existsSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { createHash } from 'node:crypto'
import { once } from 'node:events'
import { ToolRuntime } from '@deepseek-ai/dsh-tools'
import { Sidecar } from '../src-ng/sidecar.ts'
import { defineForgeTool } from '../src-ng/host.ts'
import { createExecutionGuard } from '../src-ng/execution.ts'
import {
  createReadTool, createDocumentReadTool, createSearchTool, createEditTool, createEditLinesTool, createEditSymbolTool,
  createReplaceTool, createEditChoiceTool, createSymbolsTool,
} from '../src-ng/tools.ts'
import { createFileOpsTool } from '../src-ng/tools-file-ops.ts'
import { createGovernanceTools } from '../src-ng/govern-pack.ts'
import { workdirOf } from '../src-ng/exec.ts'
import { createReadDedup } from '../src-ng/read-dedup.ts'
import { resolveLedgerAuthor } from '../src-ng/ledger-origin.ts'
import { runRequest } from '../src-ng/requests.ts'
import { resolveConfig } from '../src-ng/config.ts'
import { docxFixture, pdfFixture } from './document-fixtures.mjs'

test('retired profile settings are ignored by the dynamic tool surface', () => {
  assert.deepEqual(resolveConfig({ toolProfile: 'full', governPack: false }), resolveConfig())
  assert.deepEqual(resolveConfig({ toolProfile: 'core', governPack: true }), resolveConfig())
})

const base = mkdtempSync(path.join(tmpdir(), 'forge-ng-host-regression-'))
const previousData = process.env.DSH_FORGE_DATA_DIR
process.env.DSH_FORGE_DATA_DIR = path.join(base, 'ledger')
const sidecar = new Sidecar(Sidecar.defaultBinary())
after(() => {
  sidecar.dispose()
  if (previousData === undefined) delete process.env.DSH_FORGE_DATA_DIR
  else process.env.DSH_FORGE_DATA_DIR = previousData
  rmSync(base, { recursive: true, force: true })
})
const sdk = Object.create(ToolRuntime.prototype)
sdk.canonicalResults = new WeakMap()
sdk.concludingExecutions = new WeakSet()
const hash = text => createHash('sha256').update(text).digest('hex')

function workspace(name) {
  const root = path.join(base, name)
  mkdirSync(root)
  const observed = new Map()
  const counters = { locks: 0, intents: 0, observations: 0, activeLocks: 0, maxActiveLocks: 0 }
  const provider = {
    resolve: async file => ({ targetKey: path.resolve(file), displayPath: path.resolve(file) }),
    processPath: target => target.displayPath,
    processPathFromHostPath: file => path.resolve(file),
    stat: async target => existsSync(target.displayPath)
      ? { type: 'file', size: readFileSync(target.displayPath).length, version: hash(readFileSync(target.displayPath)) } : undefined,
    withLock: async (_key, operation) => {
      counters.locks++; counters.activeLocks++
      counters.maxActiveLocks = Math.max(counters.maxActiveLocks, counters.activeLocks)
      try { return await operation() } finally { counters.activeLocks-- }
    },
  }
  const events = {
    waterfall: async (_event, target) => {
      counters.intents++
      return observed.has(target.targetKey)
        ? { kind: 'replaceIfVersion', version: observed.get(target.targetKey) } : { kind: 'createIfAbsent' }
    },
    emit: (_event, target, state) => {
      counters.observations++
      if (state.kind === 'present') observed.set(target.targetKey, state.version)
      else observed.delete(target.targetKey)
    },
  }
  let cwd = root
  const directories = { ensure: async () => cwd }
  const agent = { id: name, session: { header: { id: name, cwd: base } }, ctx: {
    get: key => ({ fs: provider, workingDirectory: directories })[key],
  } }
  const guard = createExecutionGuard(provider, events)
  const definitions = new Map([
    createReadTool(sidecar, { workdirOf }), createDocumentReadTool(sidecar, { workdirOf }), createSearchTool(sidecar, { workdirOf }),
    createEditTool(sidecar, { workdirOf }), createEditLinesTool(sidecar), createEditSymbolTool(sidecar), createReplaceTool(sidecar), createEditChoiceTool(sidecar), createFileOpsTool(sidecar),
    createSymbolsTool(sidecar, { workdirOf }),
  ].map(factory => [factory.name, defineForgeTool(factory, guard)]))
  async function call(name, args) {
    const definition = definitions.get(name)
    const exec = { agent, arguments: args, token: Symbol(name), signal: new AbortController().signal }
    const value = await definition.execute(args, exec)
    return sdk.createSuccessResult(exec, definition, value)
  }
  return { root, agent, guard, call, counters, changeDirectory: next => { cwd = next } }
}

test('DSH attribution resolves root and child ownership against live Team state', () => {
  const rootAgent = { id: 'session-root', session: { header: { id: 'session-root', cwd: base } } }
  const childAgent = { id: 'session-child', session: { header: { id: 'session-child', cwd: base } } }
  const subagents = {
    rootOf: agent => agent === childAgent ? rootAgent : rootAgent,
    namesOf: agent => agent === childAgent ? { self: 'lead/parser', parent: 'lead' } : { self: 'lead' },
  }
  rootAgent.ctx = childAgent.ctx = { get: key => key === 'subagents' ? subagents : undefined }
  const activeTasks = [
    { id: 'task-1', revision: 3, subject: 'Implement parser', status: 'in_progress', ownerId: childAgent.id },
    { id: 'task-2', revision: 1, subject: 'Review parser', status: 'pending' },
  ]
  const services = {
    subagents: {
      rootOf: agent => agent === childAgent ? rootAgent : rootAgent,
      namesOf: agent => agent === childAgent ? { self: 'lead/parser', parent: 'lead' } : { self: 'lead' },
    },
    agentTeams: {
      enabled: true,
      isEnabled(agent) { return this.enabled && (agent === childAgent || agent === rootAgent) },
      listTasks() { return activeTasks },
      getTask(_agent, id) { return activeTasks.find(task => task.id === id) ?? { id, revision: 1, subject: 'missing', status: 'deleted' } },
    },
  }

  const child = resolveLedgerAuthor({ agent: childAgent }, undefined, services)
  assert.equal(child.actor, 'session-child')
  assert.deepEqual(child.dsh, {
    sessionId: 'session-child', agentId: 'session-child', rootSessionId: 'session-root', agentName: 'lead/parser',
    parentAgentName: 'lead', teamId: 'session-root',
    task: { id: 'task-1', revision: 3, subject: 'Implement parser', ownerId: 'session-child' },
  })
  const root = resolveLedgerAuthor({ agent: rootAgent }, undefined, {
    ...services,
    agentTeams: { ...services.agentTeams, listTasks: () => [{ id: 'task-3', revision: 2, subject: 'Root work', status: 'in_progress', ownerId: rootAgent.id }] },
  })
  assert.equal(root.dsh.agentName, 'lead')
  assert.equal(root.dsh.task.ownerId, rootAgent.id)

  const multiple = { ...services, agentTeams: { ...services.agentTeams,
    listTasks: () => [...activeTasks, { id: 'task-3', revision: 1, subject: 'Second', status: 'in_progress', ownerId: childAgent.id }] } }
  assert.throws(() => resolveLedgerAuthor({ agent: childAgent }, undefined, multiple), /pass teamTaskId/)
  assert.equal(resolveLedgerAuthor({ agent: childAgent }, 'task-1', multiple).dsh.task.id, 'task-1')
  assert.throws(() => resolveLedgerAuthor({ agent: childAgent }, 'task-1', {
    ...services, agentTeams: { ...services.agentTeams, enabled: false },
  }), /disabled/)
  assert.throws(() => resolveLedgerAuthor({ agent: childAgent }, 'task-1', {
    ...services, agentTeams: { ...services.agentTeams, getTask: () => ({ ...activeTasks[0], status: 'completed' }) },
  }), /in progress/)
  assert.throws(() => resolveLedgerAuthor({ agent: childAgent }, 'task-1', {
    ...services, agentTeams: { ...services.agentTeams, getTask: () => ({ ...activeTasks[0], ownerId: rootAgent.id }) },
  }), /owned by the current Agent/)
})

test('file mutation RPC records the resolved actor and Team task origin', async () => {
  const agent = { id: 'session-child', session: { header: { id: 'session-child', cwd: base } } }
  const root = { id: 'session-root', session: { header: { id: 'session-root', cwd: base } } }
  const subagents = { rootOf: () => root, namesOf: () => ({ self: 'lead/parser', parent: 'lead' }) }
  agent.ctx = root.ctx = { get: key => key === 'subagents' ? subagents : undefined }
  const services = {
    subagents: { rootOf: () => root, namesOf: () => ({ self: 'lead/parser', parent: 'lead' }) },
    agentTeams: {
      isEnabled: () => true,
      listTasks: () => [],
      getTask: (_agent, id) => ({ id, revision: 7, subject: 'Parser changes', status: 'in_progress', ownerId: agent.id }),
    },
  }
  let received
  const sidecarStub = { async run(request) {
    if (request.method === 'recoveryTargets') return { rendered: '', value: { files: [] } }
    received = request
    return { rendered: '', value: { status: 'ok' } }
  } }
  const exec = { cwd: base, agent, signal: new AbortController().signal, withNativeWrite: (_files, operation) => operation() }
  await runRequest(sidecarStub, { method: 'fileops', action: 'create', path: 'new.txt', reason: 'create', teamTaskId: 'task-7' }, exec, services)
  assert.equal(received.actor, 'session-child')
  assert.equal(received.teamTaskId, undefined)
  assert.deepEqual(received.dsh, {
    sessionId: 'session-child', agentId: 'session-child', rootSessionId: 'session-root', agentName: 'lead/parser',
    parentAgentName: 'lead', teamId: 'session-root',
    task: { id: 'task-7', revision: 7, subject: 'Parser changes', ownerId: 'session-child' },
  })
})

test('rollback uses one strict-safe target and pins apply to a preview plan', async () => {
  const received = []
  const written = []
  const sidecarStub = { async run(request) {
    if (request.method === 'recoveryTargets') return { rendered: '', value: { files: [] } }
    received.push(request)
    if (request.dryRun === true) return { rendered: '', value: {
      status: 'plan', planRevision: 'plan-1100', items: [{ file: 'a.ts', action: 'restore' }],
    } }
    return { rendered: '', value: { status: 'applied' } }
  } }
  const agent = { id: 'session-root', session: { header: { id: 'session-root', cwd: base } } }
  const exec = {
    cwd: base,
    agent,
    signal: new AbortController().signal,
    withNativeWrite: async (files, operation) => { written.push(...files); return operation() },
  }

  await runRequest(sidecarStub, {
    method: 'rollback', rollbackMode: 'preview', target: 'batch:1100',
    reason: 'strict selector regression',
  }, exec)
  assert.equal(received[0].batch, 1100)
  assert.equal(received[0].dryRun, true)

  await assert.rejects(() => runRequest(sidecarStub, {
    method: 'rollback', rollbackMode: 'preview', target: 'batch:1100', batch: 0,
    reason: 'obsolete selector regression',
  }, exec), /target as its only selector/)
  assert.equal(received.length, 1)

  await assert.rejects(() => runRequest(sidecarStub, {
    method: 'rollback', rollbackMode: 'apply', target: 'batch:1100', reason: 'strict selector regression',
  }, exec), /apply requires planRevision/)
  assert.equal(received.length, 1)

  await assert.rejects(() => runRequest(sidecarStub, {
    method: 'rollback', rollbackMode: 'apply', target: 'batch:1100', planRevision: 'stale-plan',
    reason: 'strict selector regression',
  }, exec), /changed since preview/)
  assert.equal(received.filter(request => request.dryRun === false).length, 0)
  assert.deepEqual(written, [])

  const applied = await runRequest(sidecarStub, {
    method: 'rollback', rollbackMode: 'apply', target: 'batch:1100', planRevision: 'plan-1100',
    reason: 'strict selector regression',
  }, exec)
  assert.equal(applied.value.status, 'applied')
  assert.equal(received.at(-2).batch, 1100)
  assert.equal(received.at(-2).dryRun, true)
  assert.equal(received.at(-1).batch, 1100)
  assert.equal(received.at(-1).dryRun, false)
  assert.equal(received.at(-1).expectedPlan, 'plan-1100')
  assert.deepEqual(written, [path.resolve(base, 'a.ts')])

  await runRequest(sidecarStub, {
    method: 'rollback', rollbackMode: 'preview', target: 'through:0', reason: 'initial-state preview',
  }, exec)
  assert.equal(received.at(-1).throughBatch, 0)
  assert.equal(received.at(-1).dryRun, true)
})

test('a Team task is revalidated inside the host write lock and previews omit ledger metadata', async () => {
  const agent = { id: 'session-child', session: { header: { id: 'session-child', cwd: base } } }
  const rootAgent = { id: 'session-root', session: { header: { id: 'session-root', cwd: base } } }
  const subagents = { rootOf: () => rootAgent, namesOf: () => ({ self: 'lead/worker', parent: 'lead' }) }
  agent.ctx = rootAgent.ctx = { get: key => key === 'subagents' ? subagents : undefined }
  let currentTask = { id: 'task-9', revision: 1, subject: 'Implement', status: 'in_progress', ownerId: agent.id }
  let reads = 0
  let dispatched = false
  const services = {
    agentTeams: { isEnabled: () => true, listTasks: () => [currentTask], getTask: () => { reads++; return currentTask } },
  }
  const exec = { cwd: base, agent, signal: new AbortController().signal, withNativeWrite: (_files, operation) => {
    currentTask = { ...currentTask, status: 'completed', revision: 2 }
    return operation()
  } }
  const sidecarStub = { async run(request) {
    if (request.method === 'recoveryTargets') return { rendered: '', value: { files: [] } }
    dispatched = true
    return { rendered: '', value: { status: 'ok' } }
  } }
  await assert.rejects(() => runRequest(sidecarStub, { method: 'fileops', action: 'create', path: 'stale.txt', reason: 'stale', teamTaskId: 'task-9' }, exec, services), /in progress/)
  assert.equal(dispatched, false)
  assert.ok(reads >= 2)

  const previewRequests = []
  await runRequest({ async run(request) {
    if (request.method === 'recoveryTargets') return { rendered: '', value: { files: [] } }
    previewRequests.push(request)
    return { rendered: '', value: {} }
  } },
    { path: path.join(base, 'preview.txt'), steps: [], method: 'edit', dryRun: true, reason: 'preview' }, exec, {})
  assert.equal(previewRequests[0].actor, undefined)
  assert.equal(previewRequests[0].dsh, undefined)
})

test('pending transaction targets are authorized and locked before reads recover them', async () => {
  const root = path.join(base, 'pending-recovery')
  mkdirSync(root)
  const target = path.join(root, 'target.txt')
  const sequence = []
  const requests = []
  const sidecarStub = { async run(request) {
    requests.push(request)
    if (request.method === 'recoveryTargets') return { rendered: '', value: { files: [target] } }
    if (request.method === 'fileops' && request.action === 'recover') {
      sequence.push('recover')
      return { rendered: 'recovered', value: { status: 'recovered', files: [target], restored: [target] } }
    }
    if (request.method === 'read') {
      sequence.push('read')
      return { rendered: 'read', value: { items: [], complete: true, total: 0 } }
    }
    throw new Error(`unexpected ${request.method}`)
  } }
  const authorized = []
  const locked = []
  const exec = {
    cwd: root,
    signal: new AbortController().signal,
    authorizeNativePaths: async files => { authorized.push(...files) },
    withNativeWrite: async (files, operation) => { locked.push([...files]); return operation() },
  }

  await runRequest(sidecarStub, { method: 'read', path: 'target.txt' }, exec)
  assert.deepEqual(authorized, [target])
  assert.deepEqual(locked, [[target]])
  assert.deepEqual(sequence, ['recover', 'read'])
  assert.deepEqual(requests.find(request => request.action === 'recover').expectedTargets, [target])
})

test('live cwd, native read rendering and aggregate search survive real SDK normalization', async () => {
  const ws = workspace('read')
  writeFileSync(path.join(ws.root, 'sample.ts'), 'export const alpha = 1;\nexport const beta = alpha;\n')
  const first = await ws.call('forge_read', { path: 'sample.ts' })
  assert.match(first.content[0].text, /<content>/)
  assert.match(first.content[0].text, new RegExp(first.value.items[0].revision))
  assert.equal(first.value.items[0].text.includes('alpha'), true)
  const batch = await ws.call('forge_read', { files: [{ path: 'sample.ts', startLine: 1, endLine: 1 }] })
  assert.equal(batch.value.items[0].index, 0)
  for (const mode of ['content', 'summary', 'count', 'files_with_matches']) {
    const result = await ws.call('forge_search', { what: 'content', mode: 'plain', pattern: 'alpha', outputMode: mode })
    assert.ok(result.value.totalMatched >= 2)
    assert.ok(!result.content[0].text.startsWith('{'))
  }
  const name = await ws.call('forge_search', { what: 'name', pattern: 'sample' })
  assert.equal(name.value.items[0].path, 'sample.ts')
  const padded = await ws.call('forge_search', { what: 'content', pattern: '', patterns: ['alpha', 'beta'],
    mode: 'auto', path: '', glob: [], multiline: false, beforeContext: 0, afterContext: 0,
    outputMode: 'content', limit: 0, cursor: null })
  assert.equal(padded.value.items.length, 2)
  const batchPadded = await ws.call('forge_read', { path: '', files: [
    { path: 'sample.ts', startLine: 0, endLine: null },
  ], format: 'text', offset: 0, limit: 0, cursor: '' })
  const unpadded = await ws.call('forge_read', { files: [{ path: 'sample.ts' }] })
  assert.deepEqual(batchPadded.value, unpadded.value)
  assert.match(batchPadded.value.items[0].text, /const beta/)
  const next = path.join(ws.root, 'changed'); mkdirSync(next)
  writeFileSync(path.join(next, 'sample.ts'), 'export const newDirectory = true;\n')
  ws.changeDirectory(next)
  assert.match((await ws.call('forge_read', { path: 'sample.ts' })).content[0].text, /newDirectory/)
})

test('batch read range errors identify the selection and preserve absolute inclusive coordinates', async () => {
  const ws = workspace('read-range-error')
  const args = { cursor: '', files: [
    { path: 'queue_order.rs', startLine: 150, endLine: 235, symbol: '' },
    { path: 'queue.rs', startLine: 1070, endLine: 290, symbol: '' },
  ], format: 'text', limit: 400, offset: 0, path: '', symbol: '' }
  const original = structuredClone(args)
  await assert.rejects(ws.call('forge_read', args), error => {
    assert.match(error.message, /EPARAM: files\[1\].*queue\.rs.*endLine \(290\).*startLine \(1070\)/)
    assert.match(error.message, /absolute inclusive line numbers/)
    assert.match(error.message, /endLine = startLine \+ N - 1/)
    assert.match(error.message, /offset\/limit do not apply/)
    return true
  })
  assert.deepEqual(args, original)

  // The actual session retry selected 1070-1145, not the swapped or count-derived range.
  const body = Array.from({ length: 1400 }, (_, i) => `line ${i + 1}`).join('\n')
  writeFileSync(path.join(ws.root, 'queue_order.rs'), body)
  writeFileSync(path.join(ws.root, 'queue.rs'), body)
  const corrected = structuredClone(args)
  corrected.files[1].endLine = 1145
  const result = await ws.call('forge_read', corrected)
  assert.equal(result.value.items.length, 2)
  assert.equal(result.value.items[0].text, body.split('\n').slice(149, 235).join('\n'))
  assert.equal(result.value.items[1].text, body.split('\n').slice(1069, 1145).join('\n'))
  assert.equal(result.value.successComplete, true)
})

test('read → edit → edit and file operations preserve observations, locks and success receipts', async () => {
  const ws = workspace('write')
  const file = path.join(ws.root, 'sample.ts')
  writeFileSync(file, 'export const alpha = 1;\n')
  const read = await ws.call('forge_read', { path: 'sample.ts' })
  const edited = await ws.call('forge_edit', { files: [{ path: 'sample.ts', revision: read.value.items[0].revision, steps: [{ find: 'export const alpha = 1;', text: 'export const alpha = 2;' }] }], reason: 'first' })
  assert.equal(edited.value.status, 'ok')
  assert.ok(Array.isArray(edited.value.reports))
  assert.match(edited.content[0].text, /batch #/)
  assert.equal(edited.meta.forgeEvidence.committed, true)
  await ws.call('forge_edit', { files: [{ path: 'sample.ts', steps: [{ find: 'alpha = 2', text: 'alpha = 3' }] }], match: 'literal', reason: 'second' })
  assert.match(readFileSync(file, 'utf8'), /alpha = 3/)
  const created = await ws.call('forge_file', { action: 'create', path: 'empty.txt', content: '', reason: 'empty file' })
  assert.equal(created.value.bytes, 0)
  assert.match(created.content[0].text, new RegExp(created.value.revision))
  const moved = await ws.call('forge_file', { action: 'move', path: 'empty.txt', destination: 'moved.txt', revision: created.value.revision, reason: 'move' })
  assert.equal(moved.value.moved, true)
  const removed = await ws.call('forge_file', { action: 'remove', path: 'moved.txt', revision: created.value.revision, reason: 'remove' })
  assert.equal(removed.value.removed, true)
  const recovered = await ws.call('forge_file', { action: 'recover' })
  assert.equal(recovered.value.status, 'clean')
  const codeSource = path.join(ws.root, 'code-source.ts')
  const codeDestination = path.join(ws.root, 'code-destination.ts')
  await ws.call('forge_file', { action: 'create', path: 'code-source.ts', content: 'export function helper() { return 1; }\nexport function stay() {}\n', reason: 'transfer fixture' })
  await ws.call('forge_file', { action: 'create', path: 'code-destination.ts', content: 'export function anchor() {}\n', reason: 'transfer fixture' })
  const transfer = await ws.call('forge_file', {
    action: 'move_code', path: 'code-source.ts', destination: 'code-destination.ts',
    sourceSymbol: 'helper', destinationAnchor: 'afterSymbol:anchor', reason: 'move helper',
  })
  assert.equal(transfer.value.moved, true)
  assert.doesNotMatch(readFileSync(codeSource, 'utf8'), /function helper/)
  assert.match(readFileSync(codeDestination, 'utf8'), /function anchor[\s\S]*function helper/)
  const paddedFile = { action: 'copy_code', path: 'code-source.ts', destination: 'code-destination.ts',
    fromLines: 'L1', destinationAnchor: '', overwrite: false, omitLeadingComment: false,
    indent: 'auto', content: '', sourceSymbol: '', revision: '', destinationRevision: null,
    reason: 'copy at start', teamTaskId: null }
  await assert.rejects(ws.call('forge_file', paddedFile), /destinationAnchor is required/)
  assert.match(readFileSync(codeDestination, 'utf8'), /^export function anchor/)
  await ws.call('forge_file', { ...paddedFile, destinationAnchor: 'after:0' })
  assert.match(readFileSync(codeDestination, 'utf8'), /^export function stay/)
  await assert.rejects(ws.call('forge_file', { action: 'remove', path: 'code-source.ts', overwrite: true }), /overwrite is only valid/)
  assert.ok(ws.counters.locks >= 6)
  assert.ok(ws.counters.intents >= 6)
  assert.ok(ws.counters.observations >= 6)
  assert.equal(ws.counters.activeLocks, 0)
})

test('workspace serialization queues writes to different file targets', async () => {
  const ws = workspace('parallel-writes')
  const results = await Promise.all([
    ws.call('forge_file', { action: 'create', path: 'first.txt', content: 'first', reason: 'parallel write' }),
    ws.call('forge_file', { action: 'create', path: 'second.txt', content: 'second', reason: 'parallel write' }),
  ])
  assert.ok(results.every(result => result.value.status === 'ok'))
  assert.equal(ws.counters.maxActiveLocks, 1)
  assert.equal(ws.counters.activeLocks, 0)
})

test('per-file CAS and ticket confirmation remain one host mutation', async () => {
  const ws = workspace('batch')
  for (const [name, text] of [['a.txt', 'one\n'], ['b.txt', 'two\n'], ['amb.txt', 'same\nsame\n']]) writeFileSync(path.join(ws.root, name), text)
  const read = await ws.call('forge_read', { files: [{ path: 'a.txt' }, { path: 'b.txt' }, { path: 'amb.txt' }] })
  const rev = new Map(read.value.items.map(item => [item.path, item.revision]))
  await ws.call('forge_edit', { files: ['a.txt', 'b.txt'].map((file, index) => ({ path: file, revision: rev.get(file), steps: [{ find: index ? 'two' : 'one', text: 'changed' }] })), reason: 'batch' })
  const ticket = await ws.call('forge_edit', { files: [{ path: 'amb.txt', steps: [{ find: 'same', text: 'chosen' }] }], reason: 'choice' })
  assert.ok(ticket.value.ticket)
  const done = await ws.call('forge_edit_choice', { ticket: ticket.value.ticket, choice: '1' })
  assert.equal(done.value.status, 'ok')
  assert.equal(done.meta.forgeEvidence.committed, true)
  assert.equal(readFileSync(path.join(ws.root, 'amb.txt'), 'utf8').match(/chosen/g).length, 1)
})

test('strict-upstream placeholders are normalized before SDK validation', async () => {
  const tool = defineForgeTool({
    name: 'nullable_arguments', description: 'test nullable optional parameters',
    parameters: {
      required: { type: 'string', required: true }, optional: { type: 'string' },
      explicitNull: { type: 'null' },
      mode: { type: 'string', enum: ['read', 'write'] }, emptyText: { type: 'string' },
      nested: { type: 'object', additionalProperties: false, properties: {
        required: { type: 'boolean', required: true }, optional: { type: 'integer' },
      } },
      rows: { type: 'array', items: { type: 'object', additionalProperties: false, properties: {
        id: { type: 'string', required: true }, label: { type: 'string' },
      } } },
    },
    output: {
      schema: { type: 'object', additionalProperties: true },
      render: (_args, value) => [{ type: 'text', text: JSON.stringify(value) }],
    },
    hygiene: { keepEmpty: ['emptyText'] },
    isConcurrencySafe: () => true,
    async execute(args) {
      return Object.fromEntries(Object.entries(args).filter(([, value]) => value !== undefined))
    },
  })
  const input = {
    required: 'keep', optional: null, explicitNull: null, mode: '', emptyText: '',
    nested: { required: true, optional: null },
    rows: [{ id: 'keep', label: null }],
  }
  const exec = { agent: { session: { header: { cwd: base } } }, arguments: input,
    token: Symbol('nullable arguments'), signal: new AbortController().signal }
  assert.equal(tool.isConcurrencySafe(input), true)
  const value = await tool.execute(input, exec)
  const result = sdk.createSuccessResult(exec, tool, value)
  assert.deepEqual(result.value, {
    required: 'keep', explicitNull: null, emptyText: '',
    nested: { required: true }, rows: [{ id: 'keep' }],
  })
  assert.match(result.content[0].text, /"explicitNull":null/)
  await assert.rejects(() => tool.execute({ required: null }, exec), /required/)
})

test('focused text edits preserve nullable options, inline matching and empty deletion', async () => {
  const ws = workspace('focused-text')
  const file = path.join(ws.root, 'sample.ts')
  writeFileSync(file, 'export const one = 1;\nexport const two = 2;\n')
  const read = await ws.call('forge_read', { path: 'sample.ts' })
  const edited = await ws.call('forge_edit', {
    files: [{ path: 'sample.ts', revision: read.value.items[0].revision, steps: [{ find: 'one = 1', text: 'one = 10' }] }],
    match: 'inline', reason: 'inline regression', dryRun: null, receipt: null, teamTaskId: null, allowSyntaxErrors: null,
  })
  assert.equal(edited.value.status, 'ok')
  assert.equal(edited.meta.forgeEvidence.committed, true)
  assert.equal(edited.meta.forgeEvidence.request.files[0].path, 'sample.ts')
  const deletion = await ws.call('forge_edit', { files: [{ path: 'sample.ts', revision: null,
    steps: [{ find: 'export const two = 2;', text: '' }] }], match: null, reason: 'delete block' })
  assert.equal(deletion.value.status, 'ok')
  assert.equal(readFileSync(file, 'utf8'), 'export const one = 10;\n')
  await ws.call('forge_edit', { files: [{ path: 'sample.ts', steps: [{ find: ' = 10', text: '' }] }], match: 'literal', reason: 'delete substring' })
  assert.equal(readFileSync(file, 'utf8'), 'export const one;\n')
})

test('line edits retain atomic CAS, original coordinates, previews and no-write validation', async () => {
  const ws = workspace('focused-lines')
  for (const file of ['a.txt', 'b.txt']) writeFileSync(path.join(ws.root, file), 'one\ntwo\nthree\nfour\n')
  const read = await ws.call('forge_read', { files: [{ path: 'a.txt' }, { path: 'b.txt' }] })
  const revision = read.value.items[0].revision
  const files = ['a.txt', 'b.txt'].map(path => ({ path, revision, steps: [
    { target: 'before:1', text: 'header', expect: null },
    { target: 'lines:2-3', text: 'TWO-THREE', expect: 'two' },
    { target: 'before:5', text: 'tail', expect: 'four' },
  ] }))
  const preview = await ws.call('forge_edit_lines', { files, dryRun: true })
  assert.equal(preview.value.status, 'preview')
  assert.equal(preview.meta.forgeEvidence.committed, false)
  assert.equal(readFileSync(path.join(ws.root, 'a.txt'), 'utf8'), 'one\ntwo\nthree\nfour\n')
  await assert.rejects(ws.call('forge_edit_lines', { files: [files[0], { ...files[1], revision: '0'.repeat(64) }], reason: 'stale second file' }), /revision/i)
  assert.equal(readFileSync(path.join(ws.root, 'a.txt'), 'utf8'), 'one\ntwo\nthree\nfour\n')
  const edited = await ws.call('forge_edit_lines', { files, reason: 'atomic lines' })
  assert.equal(edited.value.status, 'ok')
  assert.equal(edited.meta.forgeEvidence.committed, true)
  for (const file of ['a.txt', 'b.txt']) assert.equal(readFileSync(path.join(ws.root, file), 'utf8'), 'header\none\nTWO-THREE\nfour\ntail\n')
  const before = readFileSync(path.join(ws.root, 'a.txt'))
  for (const target of ['lines:1070-290', 'before:0', 'lines:9007199254740992']) {
    await assert.rejects(ws.call('forge_edit_lines', { files: [{ path: 'a.txt', steps: [{ target, text: '' }] }], reason: 'invalid selector' }), /files\[0\].steps\[0\].target/)
    assert.deepEqual(readFileSync(path.join(ws.root, 'a.txt')), before)
  }
  await ws.call('forge_edit_lines', { files: [{ path: 'a.txt', steps: [{ target: 'lines:1', text: '' }] }], reason: 'remove header' })
  assert.equal(readFileSync(path.join(ws.root, 'a.txt'), 'utf8'), 'one\nTWO-THREE\nfour\ntail\n')
})

test('symbol edits keep explicit operations, syntax protection and mutation evidence', async () => {
  const ws = workspace('focused-symbol')
  const file = path.join(ws.root, 'source.ts'), original = 'export function alpha() {}\n'
  writeFileSync(file, original)
  await ws.call('forge_read', { path: 'source.ts' })
  const args = { path: 'source.ts', symbol: 'alpha', reason: 'change symbol' }
  await assert.rejects(ws.call('forge_edit_symbol', { ...args, operation: 'replace', text: '' }), /nonempty text/)
  const invalid = { ...args, operation: 'replace', text: 'export function alpha( {' }
  const protectedEdit = await ws.call('forge_edit_symbol', invalid)
  assert.match(protectedEdit.value.reason, /syntax errors/)
  assert.equal(readFileSync(file, 'utf8'), original)
  const preview = await ws.call('forge_edit_symbol', { ...args, operation: 'replace', text: 'export function alpha() { return 1; }', dryRun: true })
  assert.equal(preview.value.status, 'preview')
  assert.equal(readFileSync(file, 'utf8'), original)
  for (const [operation, text] of [['insert_before', 'export const before = 1;'], ['insert_after', 'export const after = 2;'], ['replace', 'export function alpha() { return 3; }']]) {
    const edited = await ws.call('forge_edit_symbol', { ...args, operation, text })
    assert.equal(edited.value.status, 'ok')
    assert.equal(edited.meta.forgeEvidence.committed, true)
    assert.equal(edited.meta.forgeEvidence.request.symbol, 'alpha')
  }
  const deleted = await ws.call('forge_edit_symbol', { ...args, operation: 'delete', text: null })
  assert.equal(deleted.value.status, 'ok')
  assert.doesNotMatch(readFileSync(file, 'utf8'), /function alpha/)
  assert.match(readFileSync(file, 'utf8'), /before = 1;[\s\S]*after = 2;/)
  const allow = path.join(ws.root, 'allow.ts')
  writeFileSync(allow, original)
  await ws.call('forge_read', { path: 'allow.ts' })
  const allowed = await ws.call('forge_edit_symbol', { ...invalid, path: 'allow.ts', allowSyntaxErrors: true })
  assert.equal(allowed.value.status, 'ok')
  assert.match(readFileSync(allow, 'utf8'), /alpha\( \{/)
})

test('edit failures and ambiguity recovery retain actionable SDK rendering', async () => {
  const ws = workspace('edit-diagnostics')
  const file = path.join(ws.root, 'source.txt')
  const original = 'same\r\nsame\r\nunique tail\r\n'
  writeFileSync(file, original)
  await ws.call('forge_read', { path: 'source.txt' })
  const failed = await ws.call('forge_edit', { files: [{ path: 'source.txt', steps: [{ find: 'unique tail\n', text: '' }] }], match: 'literal', reason: 'missing literal' })
  assert.equal(failed.value.status, 'error')
  assert.match(failed.content[0].text, /step 0: literal text not found.*line endings/)
  assert.equal(readFileSync(file, 'utf8'), original)

  const duplicate = await ws.call('forge_edit', { files: [{ path: 'source.txt', steps: [{ find: 'same', text: 'changed' }] }], match: 'literal', reason: 'duplicate literal' })
  assert.equal(duplicate.value.status, 'error')
  assert.match(duplicate.content[0].text, /include more surrounding text in find, or use forge_replace/)
  assert.equal(readFileSync(file, 'utf8'), original)

  const edit = { files: [{ path: 'source.txt', steps: [{ find: 'same', text: 'changed' }] }], reason: 'resolve ambiguity' }
  const preview = await ws.call('forge_edit', { ...edit, dryRun: true })
  assert.equal(preview.value.status, 'ambiguous')
  assert.match(preview.content[0].text, /no ticket was created/)
  assert.doesNotMatch(preview.content[0].text, /resend edit with the ticket/)
  const ticket = await ws.call('forge_edit', edit)
  assert.equal(ticket.value.status, 'ticket')
  assert.match(ticket.content[0].text, /forge_edit_choice \{ticket: .*choice: "<index>"/)
  const applied = await ws.call('forge_edit_choice', { ticket: ticket.value.ticket, choice: '0' })
  assert.equal(applied.value.status, 'ok')
  assert.equal(readFileSync(file, 'utf8'), 'changed\r\nsame\r\nunique tail\r\n')
})

test('governance schema/renderer, rollback plan pinning and symbol endpoints', async () => {
  const ws = workspace('govern')
  writeFileSync(path.join(ws.root, 'source.ts'), 'export function sample() { return 1; }\nsample();\n')
  await ws.call('forge_read', { path: 'source.ts' })
  await ws.call('forge_edit', { files: [{ path: 'source.ts', steps: [{ find: 'return 1;', text: 'return 2;' }] }], match: 'literal', reason: 'change' })
  const definitions = new Map(createGovernanceTools(sidecar).map(factory => [factory.name, defineForgeTool(factory, ws.guard)]))
  {
    const invoke = (name, args) => definitions.get(name).execute(args, {
      agent: ws.agent, arguments: args, token: Symbol(name), signal: new AbortController().signal,
    })
    const history = definitions.get('forge_history')
    const args = { batch: 0, limit: 0, pathContains: '', keyword: null,
      teamId: '', teamTaskId: '', agentName: '', parentAgentName: '' }
    const exec = { agent: ws.agent, arguments: args, token: Symbol('history'), signal: new AbortController().signal }
    const result = sdk.createSuccessResult(exec, history, await history.execute(args, exec))
    assert.match(result.content[0].text, /change/)
    assert.notEqual(result.content[0].text, JSON.stringify(args))
    assert.ok((await invoke('forge_history', { batch: 1, limit: 0 })).hunks.length > 0)
    await assert.rejects(invoke('forge_history', { batch: 1, limit: 2 }), /exclusive with listing parameter limit/)
    const preview = await invoke('forge_rollback', {
      rollbackMode: 'preview', target: 'batch:1', reason: 'change', path: 'source.ts',
    })
    assert.equal(preview.status, 'plan')
    assert.ok(preview.planRevision)
    const shownPlan = /\[planRevision=([a-f0-9]{64})\]/.exec(preview.rendered)?.[1]
    assert.equal(shownPlan, preview.planRevision)
    assert.match(preview.rendered, /rollbackMode=apply/)
    assert.doesNotMatch(preview.rendered, /dryRun: false/)
    await assert.rejects(invoke('forge_rollback', {
      rollbackMode: 'apply', target: 'batch:1', reason: 'missing preview revision',
    }), error => {
      assert.match(error.message, /^apply requires planRevision/)
      return true
    })
    assert.match(readFileSync(path.join(ws.root, 'source.ts'), 'utf8'), /return 2/)
    assert.ok((await invoke('forge_trace', { files: ['source.ts'] })).files.length > 0)
    assert.equal(definitions.has('forge_project'), false)
    const rollback = definitions.get('forge_rollback')
    assert.equal(rollback.parameters.batch, undefined)
    assert.equal(rollback.parameters.latest, undefined)
    assert.equal(rollback.parameters.throughBatch, undefined)
    assert.equal(rollback.parameters.dryRun, undefined)
    assert.equal(rollback.parameters.node, undefined)
    assert.equal(rollback.parameters.version, undefined)

    const strictPreviewArgs = {
      rollbackMode: 'preview', target: 'batch:1', planRevision: null,
      reason: 'strict nullable rollback arguments', path: null, teamTaskId: null,
    }
    const strictPreviewExec = {
      agent: ws.agent, arguments: strictPreviewArgs, token: Symbol('strict-rollback-preview'),
      signal: new AbortController().signal,
    }
    const strictPreview = await rollback.execute(strictPreviewArgs, strictPreviewExec)
    assert.equal(strictPreview.status, 'plan')
    assert.ok(strictPreview.planRevision)

    const applyArgs = {
      rollbackMode: 'apply', target: 'batch:1',
      planRevision: /\[planRevision=([a-f0-9]{64})\]/.exec(strictPreview.rendered)[1], reason: 'change', path: null, teamTaskId: null,
    }
    const applyExec = {
      agent: ws.agent, arguments: applyArgs, token: Symbol('rollback-apply'),
      signal: new AbortController().signal,
    }
    const rolled = await rollback.execute(applyArgs, applyExec)
    assert.equal(rolled.status, 'applied')
    assert.match(readFileSync(path.join(ws.root, 'source.ts'), 'utf8'), /return 1/)
    for (const view of ['outline', 'definitions', 'references']) {
      const result = await ws.call('forge_symbols', { view, path: 'source.ts', symbol: view === 'outline' ? '' : 'sample', cursor: null })
      assert.ok(result.value.total > 0)
      if (view === 'references') assert.equal(result.value.items[0].evidence, 'lexical_candidate')
    }
  }
})

test('search totals count past display caps and expose incomplete scans through the SDK', async () => {
  const ws = workspace('search-counts')
  writeFileSync(path.join(ws.root, 'counts.txt'), 'needle\n'.repeat(2001))
  for (const outputMode of ['summary', 'count']) {
    const result = await ws.call('forge_search', { what: 'content', mode: 'plain', path: 'counts.txt', pattern: 'needle', outputMode })
    assert.equal(result.value.totalMatched, 2001)
    assert.equal(result.value.matchedTotal, 2001)
    assert.equal(result.value.scanComplete, true)
    if (outputMode === 'count') assert.equal(result.value.counts[0].count, 2001)
  }
  writeFileSync(path.join(ws.root, 'bad.txt'), Buffer.from([0xff, 0xfe, 0x61]))
  const incomplete = await ws.call('forge_search', { what: 'content', mode: 'plain', pattern: 'needle', outputMode: 'summary' })
  assert.equal(incomplete.value.scanComplete, false)
  assert.equal(incomplete.value.matchedObserved, 2001)
  assert.equal(incomplete.value.matchedTotal, undefined)
  assert.ok(Object.values(incomplete.value.skipReasons).some(value => value > 0))
})

test('streaming reads, mixed batches and binary revisions survive the real SDK', async () => {
  const ws = workspace('streaming')
  const large = 'abcdefghi\n'.repeat(950000)
  writeFileSync(path.join(ws.root, 'large.txt'), large)
  const result = await ws.call('forge_read', { path: 'large.txt', limit: 1 })
  assert.equal(result.value.items[0].revision, hash(large))
  assert.match(result.content[0].text, /1: abcdefghi/)
  assert.equal(result.value.nextOffset, 2)
  writeFileSync(path.join(ws.root, 'small.txt'), 'small\r\nvalue\n')
  const before = ws.counters.observations
  const batch = await ws.call('forge_read', { files: [{ path: 'small.txt' }, { path: 'missing.txt' }] })
  assert.equal(batch.value.items.length, 2)
  assert.match(batch.value.items[0].text, /small/)
  assert.equal(batch.value.items[1].error.code, 'EIO')
  assert.equal(batch.value.complete, true)
  assert.equal(batch.value.successComplete, false)
  assert.equal(batch.value.failed, 1)
  assert.equal(ws.counters.observations - before, 1)
  writeFileSync(path.join(ws.root, 'paged.txt'), 'x'.repeat(40000))
  let page = await ws.call('forge_read', { files: [{ path: 'paged.txt' }, { path: 'recovered.txt' }] })
  assert.equal(typeof page.value.nextCursor, 'string')
  writeFileSync(path.join(ws.root, 'recovered.txt'), 'recovered value')
  while (page.value.nextCursor) page = await ws.call('forge_read', { cursor: page.value.nextCursor })
  assert.ok(page.value.items.some(item => item.text === 'recovered value'))
  await ws.call('forge_edit', { files: [{ path: 'recovered.txt', steps: [{ find: 'recovered', text: 'edited' }] }], match: 'literal', reason: 'read continuation preserves host observation' })
  assert.equal(readFileSync(path.join(ws.root, 'recovered.txt'), 'utf8'), 'edited value')
  const bytes = Buffer.from([0, 1, 0xff, 0x80])
  writeFileSync(path.join(ws.root, 'raw.bin'), bytes)
  const hex = await ws.call('forge_read', { path: 'raw.bin', format: 'hex', limit: 1 })
  assert.equal(hex.value.items[0].revision, hash(bytes))
  assert.equal(hex.value.items[0].view, 'hex')
  assert.match(hex.content[0].text.toLowerCase(), /00 01 ff 80/)
  const moved = await ws.call('forge_file', { action: 'move', path: 'raw.bin', destination: 'moved.bin', revision: hex.value.items[0].revision, reason: 'binary revision round trip' })
  assert.equal(moved.value.moved, true)
  assert.deepEqual(readFileSync(path.join(ws.root, 'moved.bin')), bytes)
})

test('document formats auto-detect and preserve structured values through the SDK', async () => {
  const ws = workspace('documents')
  const csv = Buffer.from('\ufeffname,note\r\n绫织,"a,b\nsecond line"\r\n', 'utf16le')
  writeFileSync(path.join(ws.root, 'sample.csv'), csv)
  const table = await ws.call('forge_read_document', { path: 'sample.csv', encoding: 'utf-16le' })
  assert.equal(table.value.format, 'csv')
  assert.equal(table.value.revision, hash(csv))
  assert.deepEqual(table.value.columns, ['name', 'note'])
  assert.deepEqual(table.value.items[0].cells, ['绫织', 'a,b\nsecond line'])
  const padded = await ws.call('forge_read_document', { path: 'sample.csv', format: 'auto', encoding: 'auto',
    headerMode: 'first-row-header', offset: 0, limit: 0 })
  assert.equal(padded.value.encoding, 'utf-16le')
  assert.deepEqual(padded.value.columns, ['name', 'note'])
  const noHeader = await ws.call('forge_read_document', { path: 'sample.csv', headerMode: 'no-header' })
  assert.deepEqual(noHeader.value.items[0].cells, ['name', 'note'])
  await assert.rejects(ws.call('forge_read_document', { path: 'sample.csv', format: 'text' }), /format.*one of/)
  writeFileSync(path.join(ws.root, 'sample.tsv'), 'name\tvalue\none\ttwo\n')
  const tsv = await ws.call('forge_read_document', { path: 'sample.tsv' })
  assert.deepEqual(tsv.value.items[0].cells, ['one', 'two'])
  const raw = await ws.call('forge_read', { path: 'sample.tsv', format: 'text', limit: 1 })
  assert.match(raw.value.items[0].text, /name\tvalue/)
  writeFileSync(path.join(ws.root, 'sample.docx'), docxFixture())
  const word = await ws.call('forge_read_document', { path: 'sample.docx' })
  assert.equal(word.value.format, 'docx')
  assert.match(word.value.items.map(item => item.text).join('\n'), /绫织 & Forge/)
  assert.ok(word.value.items.some(item => item.text.includes('Cell value') && Number.isInteger(item.table)))
  writeFileSync(path.join(ws.root, 'sample.pdf'), pdfFixture())
  const pdf = await ws.call('forge_read_document', { path: 'sample.pdf' })
  assert.equal(pdf.value.format, 'pdf')
  assert.match(pdf.value.items[0].text, /Hello Forge PDF/)
  assert.equal(pdf.value.items[0].page, 1)
  const longCell = '甲"\\'.repeat(12000)
  writeFileSync(path.join(ws.root, 'long.csv'), `"${longCell.replaceAll('"', '""')}"\n`)
  let request = { path: 'long.csv', headerMode: 'no-header' }, fragments = '', pages = 0
  for (;;) {
    const page = await ws.call('forge_read_document', request)
    assert.equal(page.value.items[0].recordEncoding, 'json')
    fragments += page.value.items[0].text
    assert.ok(++pages < 10)
    if (page.value.complete) break
    request = { ...request, revision: page.value.revision, offset: page.value.nextOffset, charOffset: page.value.nextCharOffset ?? 0 }
  }
  assert.deepEqual(JSON.parse(fragments).cells, [longCell])
  assert.ok(pages > 1)
})

test('stat and binary copy preserve the read/write boundary and CAS through the SDK', async () => {
  const ws = workspace('stat-copy')
  const bytes = Buffer.from([0, 0xff, 1, 2])
  writeFileSync(path.join(ws.root, 'source.bin'), bytes)
  const state = await ws.call('forge_file', { action: 'stat', path: 'source.bin' })
  assert.equal(state.value.revision, hash(bytes))
  assert.equal(state.value.bytes, 4)
  assert.equal(state.value.exists, true)
  assert.equal(ws.counters.intents, 0)
  assert.equal(ws.counters.locks, 0)
  const missing = await ws.call('forge_file', { action: 'stat', path: 'missing.bin' })
  assert.equal(missing.value.revision, 'absent')
  const copy = await ws.call('forge_file', { action: 'copy', path: 'source.bin', destination: 'copy.bin', revision: state.value.revision, reason: 'copy fixture' })
  assert.equal(copy.value.copied, true)
  assert.equal(copy.meta.forgeEvidence.committed, true)
  assert.deepEqual(readFileSync(path.join(ws.root, 'copy.bin')), bytes)
  assert.equal(ws.counters.intents, 1, 'only destination needs write intent')
  await assert.rejects(ws.call('forge_file', { action: 'copy', path: 'source.bin', destination: 'copy.bin', revision: state.value.revision, reason: 'no clobber' }), /destination exists/)
  assert.deepEqual(readFileSync(path.join(ws.root, 'copy.bin')), bytes)
})

test('preview is read-only and directory replacement observes its own pinned inputs', async () => {
  const ws = workspace('preview')
  writeFileSync(path.join(ws.root, 'source.ts'), 'export const answer = 1;\n')
  const preview = await ws.call('forge_edit', { files: [{ path: 'source.ts', steps: [{ find: 'answer = 1', text: 'answer = 2' }] }], match: 'literal', dryRun: true })
  assert.equal(preview.value.status, 'preview')
  assert.equal(preview.meta.forgeEvidence.committed, false)
  assert.equal(preview.value.applied, 0)
  assert.equal(preview.value.wouldApply, 1)
  assert.match(readFileSync(path.join(ws.root, 'source.ts'), 'utf8'), /answer = 1/)
  assert.equal(ws.counters.intents, 0)
  assert.equal(ws.counters.locks, 0)
  assert.deepEqual((await sidecar.run({ method: 'history', root: ws.root, rootSessionId: ws.agent.session.header.id })).value.items, [])
  writeFileSync(path.join(ws.root, 'a.txt'), 'old old\r\n')
  writeFileSync(path.join(ws.root, 'b.txt'), 'old\n')
  await assert.rejects(ws.call('forge_replace', { pattern: 'old', replacement: 'new', path: '' }), /missing required property "path"/)
  const changed = await ws.call('forge_replace', { path: '.', pattern: 'old', replacement: 'new', glob: ['*.txt'],
    maxReplacements: 0, reason: 'replace literal throughout scope' })
  assert.equal(changed.value.matched, 3)
  assert.equal(changed.value.filesMatched, 2)
  assert.equal(changed.meta.forgeEvidence.committed, true)
  assert.equal(readFileSync(path.join(ws.root, 'a.txt'), 'utf8'), 'new new\r\n')
  assert.equal(readFileSync(path.join(ws.root, 'b.txt'), 'utf8'), 'new\n')
  assert.equal(ws.counters.activeLocks, 0)
})

test('multiline search has exact coordinates and stable aggregate/cursor counts', async () => {
  const ws = workspace('multiline')
  writeFileSync(path.join(ws.root, 'sample.txt'), 'alpha\nbeta\nalpha\nbeta')
  const args = { what: 'content', path: 'sample.txt', mode: 'regex', pattern: 'alpha\\nbeta', multiline: true }
  const summary = await ws.call('forge_search', { ...args, outputMode: 'summary' })
  assert.equal(summary.value.matchedTotal, 2)
  const first = await ws.call('forge_search', { ...args, limit: 1 })
  assert.equal(first.value.items[0].line, 1)
  assert.equal(first.value.items[0].endLine, 2)
  assert.equal(first.value.items[0].endCol, 4)
  const next = await ws.call('forge_search', { ...args, limit: 1, cursor: first.value.nextCursor })
  assert.equal(next.value.items[0].line, 3)
  assert.equal(next.value.totalMatched, 2)
  assert.equal(next.value.pageComplete, true)
})

test('Native read dedup wraps fresh sidecar execution without replacing its value', async () => {
  const ws = workspace('read-dedup-integration'), listeners = new Map()
  ws.agent.session.id = 'read-dedup-integration'
  ws.agent.session.surface = { contentGeneration: 0 }
  const projection = createReadDedup({ on: (name, listener) => { listeners.set(name, listener); return () => listeners.delete(name) } })
  const definition = projection.wrap(defineForgeTool(createReadTool(sidecar, { workdirOf }), ws.guard))
  sdk.contentFinalizers = new WeakMap()
  const args = { path: 'source.txt' }
  writeFileSync(path.join(ws.root, 'source.txt'), 'line of repeated evidence\n'.repeat(100))
  async function read(callId) {
    const exec = { name: 'forge_read', callId, agent: ws.agent, arguments: args, token: Symbol(callId), signal: new AbortController().signal }
    const value = await definition.execute(args, exec)
    const original = sdk.createSuccessResult(exec, definition, value)
    sdk.contentFinalizers.set(exec, definition.finalizeContent)
    const result = sdk.applyFinalContent(exec, original)
    listeners.get('internal/dispatch')('emit', 'tools/result', [exec, result])
    return { exec, result, original }
  }
  try {
    const first = await read('first-read')
    const message = { id: 'first-message', role: 'tool', toolCallId: 'first-read', source: { kind: 'tool', callId: 'first-read' }, content: first.result.content, isError: false }
    listeners.get('internal/dispatch')('emit', 'session/event', [ws.agent.session, { type: 'tool/result', data: { message } }])
    const request = { sessionId: ws.agent.session.id, signal: new AbortController().signal, messages: [
      { role: 'assistant', source: { kind: 'model' }, content: [{ type: 'tool-call', id: 'first-read', name: 'forge_read', arguments: JSON.stringify(args) }] }, message,
    ] }
    for await (const _ of listeners.get('llm/stream')(request, async function* () { yield { type: 'finish', reason: { kind: 'tool-calls' } } })) {}
    const observed = ws.counters.observations
    const repeated = await read('second-read')
    assert.match(repeated.result.content[0].text, /Unchanged read/)
    assert.equal(repeated.result.value, repeated.original.value)
    assert.equal(ws.counters.observations, observed + 1, 'fresh file I/O/observation still runs')
    assert.match(repeated.result.value.items[0].text, /line of repeated evidence/)
    writeFileSync(path.join(ws.root, 'source.txt'), 'changed content\n')
    assert.match((await read('third-read')).result.content[0].text, /changed content/)
  } finally { projection.dispose() }
})

test('sidecar exit restarts on next request; pre-aborted calls never dispatch', async () => {
  assert.equal(await sidecar.ping(), true)
  const previous = sidecar.child
  const exit = once(previous, 'exit'); previous.kill(); await exit
  assert.equal(await sidecar.ping(), true)
  assert.notEqual(sidecar.child, previous)
  const signal = AbortSignal.abort()
  await assert.rejects(sidecar.call({ method: 'read', root: base, path: 'absent' }, signal), { name: 'AbortError' })
  assert.equal(sidecar.pending.size, 0)
})
