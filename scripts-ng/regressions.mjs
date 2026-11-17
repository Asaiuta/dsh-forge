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
import { createReadTool, createSearchTool, createEditTool, createSymbolsTool } from '../src-ng/tools.ts'
import { createFileOpsTool } from '../src-ng/tools-file-ops.ts'
import { createGovernTool } from '../src-ng/discovery.ts'
import { mountGovernPack, selectGovernPack } from '../src-ng/govern-pack.ts'
import { workdirOf } from '../src-ng/exec.ts'
import { createReadDedup } from '../src-ng/read-dedup.ts'
import { docxFixture, pdfFixture } from './document-fixtures.mjs'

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
  const counters = { locks: 0, intents: 0, observations: 0, activeLocks: 0 }
  const provider = {
    resolve: async file => ({ targetKey: path.resolve(file), displayPath: path.resolve(file) }),
    processPath: target => target.displayPath,
    processPathFromHostPath: file => path.resolve(file),
    stat: async target => existsSync(target.displayPath)
      ? { type: 'file', size: readFileSync(target.displayPath).length, version: hash(readFileSync(target.displayPath)) } : undefined,
    withLock: async (_key, operation) => {
      counters.locks++; counters.activeLocks++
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
    createReadTool(sidecar, { workdirOf }), createSearchTool(sidecar, { workdirOf }),
    createEditTool(sidecar, { workdirOf }), createFileOpsTool(sidecar),
    createSymbolsTool(sidecar, { workdirOf }), createGovernTool(sidecar),
  ].map(factory => [factory.name, defineForgeTool(factory, guard)]))
  async function call(name, args) {
    const definition = definitions.get(name)
    const exec = { agent, arguments: args, token: Symbol(name), signal: new AbortController().signal }
    const value = await definition.execute(args, exec)
    return sdk.createSuccessResult(exec, definition, value)
  }
  return { root, agent, guard, call, counters, changeDirectory: next => { cwd = next } }
}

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
  const next = path.join(ws.root, 'changed'); mkdirSync(next)
  writeFileSync(path.join(next, 'sample.ts'), 'export const newDirectory = true;\n')
  ws.changeDirectory(next)
  assert.match((await ws.call('forge_read', { path: 'sample.ts' })).content[0].text, /newDirectory/)
})

test('read → edit → edit and file operations preserve observations, locks and success receipts', async () => {
  const ws = workspace('write')
  const file = path.join(ws.root, 'sample.ts')
  writeFileSync(file, 'export const alpha = 1;\n')
  const read = await ws.call('forge_read', { path: 'sample.ts' })
  const edited = await ws.call('forge_edit', { path: 'sample.ts', revision: read.value.items[0].revision,
    steps: [{ find: 'export const alpha = 1;', replaceWith: 'export const alpha = 2;' }], reason: 'first' })
  assert.equal(edited.value.status, 'ok')
  assert.ok(Array.isArray(edited.value.reports))
  assert.match(edited.content[0].text, /batch #/)
  assert.equal(edited.meta.forgeEvidence.committed, true)
  await ws.call('forge_edit', { path: 'sample.ts', steps: [{ find: 'alpha = 2', replaceWith: 'alpha = 3' }], match: 'literal', reason: 'second' })
  assert.match(readFileSync(file, 'utf8'), /alpha = 3/)
  const created = await ws.call('forge_file', { action: 'create', path: 'empty.txt', content: '', reason: 'empty file' })
  assert.equal(created.value.bytes, 0)
  assert.match(created.content[0].text, new RegExp(created.value.revision))
  const moved = await ws.call('forge_file', { action: 'move', path: 'empty.txt', destination: 'moved.txt', revision: created.value.revision, reason: 'move' })
  assert.equal(moved.value.moved, true)
  const removed = await ws.call('forge_file', { action: 'remove', path: 'moved.txt', revision: created.value.revision, reason: 'remove' })
  assert.equal(removed.value.removed, true)
  assert.ok(ws.counters.locks >= 6)
  assert.ok(ws.counters.intents >= 6)
  assert.ok(ws.counters.observations >= 6)
  assert.equal(ws.counters.activeLocks, 0)
})

test('per-file CAS and ticket confirmation remain one host mutation', async () => {
  const ws = workspace('batch')
  for (const [name, text] of [['a.txt', 'one\n'], ['b.txt', 'two\n'], ['amb.txt', 'same\nsame\n']]) writeFileSync(path.join(ws.root, name), text)
  const read = await ws.call('forge_read', { files: [{ path: 'a.txt' }, { path: 'b.txt' }, { path: 'amb.txt' }] })
  const rev = new Map(read.value.items.map(item => [item.path, item.revision]))
  await ws.call('forge_edit', { files: ['a.txt', 'b.txt'].map((file, index) => ({ path: file, revision: rev.get(file),
    steps: [{ find: index ? 'two' : 'one', replaceWith: 'changed' }] })), reason: 'batch' })
  const ticket = await ws.call('forge_edit', { path: 'amb.txt', steps: [{ find: 'same', replaceWith: 'chosen' }], reason: 'choice' })
  assert.ok(ticket.value.ticket)
  const done = await ws.call('forge_edit', { ticket: ticket.value.ticket, choice: '1' })
  assert.equal(done.value.status, 'ok')
  assert.equal(readFileSync(path.join(ws.root, 'amb.txt'), 'utf8').match(/chosen/g).length, 1)
})

test('strict-upstream step filler is normalized, a non-zero coordinate still fails', async () => {
  const ws = workspace('filler')
  writeFileSync(path.join(ws.root, 'a.ts'), 'export const one = 1;\n')
  writeFileSync(path.join(ws.root, 'b.ts'), 'export const two = 2;\n')
  await ws.call('forge_read', { files: [{ path: 'a.ts' }, { path: 'b.ts' }] })
  // What a strict function-schema upstream sends: every declared step property
  // present, each at its empty/zero form. None of it carries intent.
  const filler = { start: 0, end: 0, after: 0, text: '', expect: '', inline: false }
  const single = await ws.call('forge_edit', { path: 'a.ts', reason: 'filler single step',
    steps: [{ find: 'export const one = 1;', replaceWith: 'export const one = 10;', ...filler }] })
  assert.equal(single.value.status, 'ok')
  assert.match(readFileSync(path.join(ws.root, 'a.ts'), 'utf8'), /one = 10/)
  const batch = await ws.call('forge_edit', { reason: 'filler multi-file batch', files: [
    { path: 'a.ts', steps: [{ find: 'export const one = 10;', replaceWith: 'export const one = 11;', ...filler }] },
    { path: 'b.ts', steps: [{ find: 'export const two = 2;', replaceWith: 'export const two = 20;', ...filler }] },
  ] })
  assert.equal(batch.value.status, 'ok')
  assert.match(readFileSync(path.join(ws.root, 'b.ts'), 'utf8'), /two = 20/)
  // Normalization stops at the default form: a real line coordinate next to find
  // is still the caller contradicting itself, and the trade stays refused.
  const misuse = await ws.call('forge_edit', { path: 'a.ts', reason: 'real misuse',
    steps: [{ find: 'export const one = 11;', replaceWith: 'export const one = 12;', start: 3 }] })
  assert.match(misuse.value.reason, /cannot use start/)
})

test('an empty find filler leaves a numbered range as a range', async () => {
  const ws = workspace('empty-find-range')
  writeFileSync(path.join(ws.root, 'c.ts'), 'one\ntwo\nthree\nfour\n')
  await ws.call('forge_read', { path: 'c.ts' })
  // The same strict upstream also fills find/replaceWith with '' on a range
  // step. '' names no locator, so the numbered range must still pick the verb.
  const filler = { find: '', replaceWith: '', after: 0, inline: false }
  const replaced = await ws.call('forge_edit', { path: 'c.ts', reason: 'range behind an empty find',
    steps: [{ start: 2, end: 3, text: 'TWO-THREE', expect: 'two', ...filler }] })
  assert.equal(replaced.value.status, 'ok')
  assert.equal(readFileSync(path.join(ws.root, 'c.ts'), 'utf8'), 'one\nTWO-THREE\nfour\n')
})

test('governance schema/renderer, rollback plan pinning and symbol endpoints', async () => {
  const ws = workspace('govern')
  writeFileSync(path.join(ws.root, 'source.ts'), 'export function sample() { return 1; }\nsample();\n')
  await ws.call('forge_read', { path: 'source.ts' })
  await ws.call('forge_edit', { path: 'source.ts', steps: [{ find: 'return 1;', replaceWith: 'return 2;' }], match: 'literal', reason: 'change' })
  const definitions = new Map()
  const dispose = mountGovernPack({ tools: {
    register: (definition, options) => { definitions.set(definition.name, { definition, when: options.when }); return () => {} },
  } }, sidecar, ws.guard)
  try {
    selectGovernPack(ws.agent)
    const history = definitions.get('forge_history').definition
    const args = { limit: 5 }
    const exec = { agent: ws.agent, arguments: args, token: Symbol('history'), signal: new AbortController().signal }
    const result = sdk.createSuccessResult(exec, history, await history.execute(args, exec))
    assert.match(result.content[0].text, /change/)
    assert.notEqual(result.content[0].text, JSON.stringify(args))
    const rolled = await ws.call('forge_govern', { action: 'rollback', latest: true, dryRun: false })
    assert.equal(rolled.value.status, 'applied')
    assert.match(readFileSync(path.join(ws.root, 'source.ts'), 'utf8'), /return 1/)
    for (const view of ['outline', 'definitions', 'references']) {
      const result = await ws.call('forge_symbols', { view, path: 'source.ts', ...(view === 'outline' ? {} : { symbol: 'sample' }) })
      assert.ok(result.value.total > 0)
      if (view === 'references') assert.equal(result.value.items[0].evidence, 'lexical_candidate')
    }
  } finally { if (typeof dispose === 'function') dispose() }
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
  await ws.call('forge_edit', { path: 'recovered.txt', match: 'literal', steps: [{ find: 'recovered', replaceWith: 'edited' }], reason: 'read continuation preserves host observation' })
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
  const table = await ws.call('forge_read', { path: 'sample.csv', encoding: 'utf-16le' })
  assert.equal(table.value.format, 'csv')
  assert.equal(table.value.revision, hash(csv))
  assert.deepEqual(table.value.columns, ['name', 'note'])
  assert.deepEqual(table.value.items[0].cells, ['绫织', 'a,b\nsecond line'])
  writeFileSync(path.join(ws.root, 'sample.tsv'), 'name\tvalue\none\ttwo\n')
  const tsv = await ws.call('forge_read', { path: 'sample.tsv' })
  assert.deepEqual(tsv.value.items[0].cells, ['one', 'two'])
  const raw = await ws.call('forge_read', { path: 'sample.tsv', format: 'text', limit: 1 })
  assert.match(raw.value.items[0].text, /name\tvalue/)
  writeFileSync(path.join(ws.root, 'sample.docx'), docxFixture())
  const word = await ws.call('forge_read', { path: 'sample.docx' })
  assert.equal(word.value.format, 'docx')
  assert.match(word.value.items.map(item => item.text).join('\n'), /绫织 & Forge/)
  assert.ok(word.value.items.some(item => item.text.includes('Cell value') && Number.isInteger(item.table)))
  writeFileSync(path.join(ws.root, 'sample.pdf'), pdfFixture())
  const pdf = await ws.call('forge_read', { path: 'sample.pdf' })
  assert.equal(pdf.value.format, 'pdf')
  assert.match(pdf.value.items[0].text, /Hello Forge PDF/)
  assert.equal(pdf.value.items[0].page, 1)
  const longCell = '甲"\\'.repeat(12000)
  writeFileSync(path.join(ws.root, 'long.csv'), `"${longCell.replaceAll('"', '""')}"\n`)
  let request = { path: 'long.csv', header: false }, fragments = '', pages = 0
  for (;;) {
    const page = await ws.call('forge_read', request)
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
  const preview = await ws.call('forge_edit', { path: 'source.ts', steps: [{ find: 'answer = 1', replaceWith: 'answer = 2' }], match: 'literal', dryRun: true })
  assert.equal(preview.value.status, 'preview')
  assert.equal(preview.meta.forgeEvidence.committed, false)
  assert.equal(preview.value.applied, 0)
  assert.equal(preview.value.wouldApply, 1)
  assert.match(readFileSync(path.join(ws.root, 'source.ts'), 'utf8'), /answer = 1/)
  assert.equal(ws.counters.intents, 0)
  assert.equal(ws.counters.locks, 0)
  assert.deepEqual((await sidecar.run({ method: 'history', root: ws.root })).value.items, [])
  writeFileSync(path.join(ws.root, 'a.txt'), 'old old\r\n')
  writeFileSync(path.join(ws.root, 'b.txt'), 'old\n')
  const changed = await ws.call('forge_edit', { path: '.', pattern: 'old', replacement: 'new', glob: ['*.txt'], reason: 'replace literal throughout scope' })
  assert.equal(changed.value.matched, 3)
  assert.equal(changed.value.filesMatched, 2)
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
