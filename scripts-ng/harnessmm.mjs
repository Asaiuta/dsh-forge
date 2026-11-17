import assert from 'node:assert/strict'
import { test, after } from 'node:test'
import { createHash } from 'node:crypto'
import { existsSync, mkdtempSync, mkdirSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { ToolRuntime } from '@deepseek-ai/dsh-tools'
import * as llmSdk from '@deepseek-ai/dsh-llm'
import { Sidecar } from '../src-ng/sidecar.ts'
import { defineForgeTool } from '../src-ng/host.ts'
import { createExecutionGuard } from '../src-ng/execution.ts'
import { createReadTool, createEditTool } from '../src-ng/tools.ts'
import { createFileOpsTool } from '../src-ng/tools-file-ops.ts'
import { createGovernTool } from '../src-ng/discovery.ts'
import { mountGovernPack } from '../src-ng/govern-pack.ts'
import { createReadDedup } from '../src-ng/read-dedup.ts'
import { workdirOf } from '../src-ng/exec.ts'
import { AUTHOR_INSTRUCTIONS, installHarness } from '../src/harnessmm-plugin.ts'
import { verifyCertificates } from '../src/harnessmm.ts'

// Same normalization seam as regressions.mjs: real NG I/O, SDK output validation
// and finalization. Only the event bus and model response are offline fixtures.
const base = mkdtempSync(path.join(tmpdir(), 'forge-ng-harnessmm-'))
const priorData = process.env.DSH_FORGE_DATA_DIR
process.env.DSH_FORGE_DATA_DIR = path.join(base, 'ledger')
const sidecar = new Sidecar(Sidecar.defaultBinary())
const runtime = Object.create(ToolRuntime.prototype)
runtime.canonicalResults = new WeakMap()
runtime.concludingExecutions = new WeakSet()
runtime.contentFinalizers = new WeakMap()
const hash = bytes => createHash('sha256').update(bytes).digest('hex')
const check = (path, equals) => ({ path, equals })
const action = (name, args) => ({ name, args })
const complete = [check(['value', 'complete'], true)]
const committed = [check(['value', 'status'], 'ok')]
const successfulBatch = [check(['value', 'successComplete'], true), check(['value', 'failed'], 0)]

function graph(rows) {
  return { version: 1, root: { action: rows[0].action, accept: rows[0].accept }, nodes: rows.slice(1).map((row, index) => {
    const predecessor = index === 0 ? 'root' : `next${index}`
    return { id: `next${index + 1}`, after: [predecessor], action: row.action,
      when: rows[index].accept.map(condition => ({ node: predecessor, ...condition })), accept: row.accept, watches: [] }
  }) }
}

function fixture(name, { deduplicate = false, enabled = true } = {}) {
  const root = path.join(base, name)
  mkdirSync(root)
  const observed = new Map(), events = [], handlers = new Map(), sections = new Map(), registrations = new Map()
  const counts = { forwarded: 0, observations: 0, locks: 0, executions: 0 }
  const abort = new AbortController()
  const provider = {
    resolve: async (file, { cwd = root } = {}) => ({ targetKey: path.resolve(cwd, file), displayPath: path.resolve(cwd, file) }),
    processPath: target => target.displayPath,
    processPathFromHostPath: file => path.resolve(file),
    stat: async target => {
      if (!existsSync(target.displayPath)) return undefined
      const stat = statSync(target.displayPath)
      return stat.isDirectory() ? { type: 'directory', size: stat.size, version: String(stat.mtimeMs) }
        : { type: 'file', size: stat.size, version: hash(readFileSync(target.displayPath)) }
    },
    withLock: async (_key, operation) => { counts.locks++; return operation() },
  }
  const directories = { ensure: async () => root }
  const fsEvents = {
    waterfall: async (_event, target) => observed.has(target.targetKey)
      ? { kind: 'replaceIfVersion', version: observed.get(target.targetKey) } : { kind: 'createIfAbsent' },
    emit: (_event, target, state) => {
      counts.observations++
      if (state.kind === 'present') observed.set(target.targetKey, state.version)
      else observed.delete(target.targetKey)
    },
  }
  const agent = { id: name, session: { id: name, header: { id: name, cwd: root }, surface: { contentGeneration: 0 } },
    ctx: { get: key => ({ fs: provider, workingDirectory: directories })[key] } }
  const host = {
    on(event, listener) {
      const listeners = handlers.get(event) ?? []
      listeners.push(listener); handlers.set(event, listeners)
      return () => { const index = listeners.indexOf(listener); if (index >= 0) listeners.splice(index, 1) }
    },
    systemPrompt: { section(section) {
      assert.equal(sections.has(section.name), false, 'scheduler prompt must be registered once')
      sections.set(section.name, section.text)
      return () => sections.delete(section.name)
    } },
    tools: { register(definition, options = {}) {
      registrations.set(definition.name, { definition, when: options.when })
      return () => registrations.delete(definition.name)
    } },
    llm: { stream() { throw new Error('selector/provider request is outside the offline test budget') } },
  }
  const dispatch = (event, ...args) => {
    for (const listener of [...(handlers.get('internal/dispatch') ?? [])]) listener('emit', event, args)
    for (const listener of [...(handlers.get(event) ?? [])]) listener(...args)
  }
  const middleware = (event, args, terminal) => {
    let next = terminal
    for (const listener of [...(handlers.get(event) ?? [])].reverse()) {
      const previous = next
      next = () => listener(...args, previous)
    }
    return next()
  }
  const dedup = deduplicate ? createReadDedup(host) : undefined
  const guard = createExecutionGuard(provider, fsEvents)
  for (const factory of [createReadTool(sidecar, { workdirOf }), createEditTool(sidecar, { workdirOf }),
    createFileOpsTool(sidecar), createGovernTool(sidecar)]) {
    const definition = defineForgeTool(factory, guard, { fs: provider, events: fsEvents })
    host.tools.register(dedup?.wrap(definition) ?? definition)
  }
  const disposePack = mountGovernPack(host, sidecar, guard)
  assert.equal(typeof disposePack, 'function')
  const mount = active => installHarness(host, { enabled: active, selector: 'abstain', admissionThresholdTokens: 1024 }, llmSdk,
    () => ({ audit: event => events.push(event), close() {} }))
  let disposeHarness = mount(enabled)
  const task = llmSdk.createUserMessage({ source: { kind: 'user-rpc', requestId: name }, content: [{ type: 'text', text: 'Perform the fixed local file task and verify the result.' }] })
  let messages = [task], step = 0, turn = 1, serial = 0
  const surface = () => [...registrations.values()].filter(entry => !entry.when || entry.when({ agent })).map(({ definition }) => ({
    name: definition.name, description: definition.description, parameters: definition.parameters,
  }))
  async function model(rows) {
    const decision = await middleware('agent/pre-step', [{ agent, turn, step: ++step,
      messages: step === 1 ? [task] : [], signal: abort.signal }], async () => ({ kind: 'enter' }))
    assert.equal(decision.kind, 'enter')
    const request = { provider: 'offline-fixture', model: 'literal-responses', sessionId: agent.session.id,
      signal: abort.signal, messages: [...messages], tools: surface() }
    llmSdk.markAgentLoopRequest(request)
    const rootCall = rows ? { type: 'tool-call', id: `model-call-${++serial}`, name: rows[0].action.name, arguments: JSON.stringify(rows[0].action.args) } : undefined
    const assembler = new llmSdk.BlockAssembler()
    for await (const chunk of middleware('llm/stream', [request], async function* () {
      counts.forwarded++
      const blocks = rootCall ? [{ type: 'text', text: `<forge_edg>${JSON.stringify(graph(rows))}</forge_edg>` }, rootCall]
        : [{ type: 'text', text: 'Returned to the model.' }]
      for (const [index, block] of blocks.entries()) yield { type: 'block-end', index, block }
      yield { type: 'finish', reason: { kind: rootCall ? 'tool-calls' : 'stop' } }
    })) assembler.push(chunk)
    const blocks = assembler.blocks()
    messages.push({ role: 'assistant', id: `assistant-${turn}-${step}`, source: { kind: 'model' }, content: blocks })
    return blocks.find(block => block.type === 'tool-call')
  }
  async function execute(call) {
    assert.ok(call, 'a tool call must come from the actual HarnessMM stream')
    const entry = registrations.get(call.name)
    assert.ok(entry && (!entry.when || entry.when({ agent })), 'tool must be admitted at dispatch')
    const args = JSON.parse(call.arguments), definition = entry.definition
    const exec = { agent, name: call.name, callId: call.id, arguments: args, token: Symbol(call.id), signal: abort.signal }
    let canonicalValue
    const result = await middleware('tools/execute', [exec], async () => {
      counts.executions++
      const value = await definition.execute(args, exec)
      const normalized = runtime.createSuccessResult(exec, definition, value)
      canonicalValue = normalized.value
      if (definition.finalizeContent) runtime.contentFinalizers.set(exec, definition.finalizeContent)
      return runtime.applyFinalContent(exec, normalized)
    })
    assert.strictEqual(result.value, canonicalValue, 'final display projection preserves the SDK value identity')
    dispatch('tools/result', exec, result)
    const message = { role: 'tool', id: `message-${call.id}`, source: { kind: 'tool', callId: call.id },
      toolCallId: call.id, content: result.content, isError: result.isError }
    dispatch('session/event', agent.session, { type: 'tool/result', data: { message } })
    messages.push(message)
    return result
  }
  return {
    root, agent, events, counts, sections, surface, model, execute,
    reset() { dispatch('agent/turn-stopping', { agent }); turn++; step = 0; messages = [task] },
    setEnabled(active) { disposeHarness(); disposeHarness = mount(active) },
    close() { disposeHarness(); dedup?.dispose(); disposePack() },
  }
}

function synthetic(call) { assert.ok(call?.id.startsWith('forge-edg-'), 'continuation bypasses the scripted model') }

test('NG read → CAS edit → verify runs through installHarness and real SDK results', async () => {
  const f = fixture('read-edit')
  try {
    const file = path.join(f.root, 'sample.ts'), before = 'export const value = 1;\n', after = 'export const value = 2;\n'
    writeFileSync(file, before)
    const revision = hash(before)
    const rows = [
      { action: action('forge_read', { path: 'sample.ts' }), accept: [check(['value', 'items', 0, 'revision'], revision)] },
      { action: action('forge_edit', { path: 'sample.ts', revision, steps: [{ find: before.trim(), replaceWith: after.trim() }], reason: 'HarnessMM integration' }), accept: committed },
      { action: action('forge_read', { path: 'sample.ts' }), accept: [check(['value', 'items', 0, 'revision'], hash(after))] },
    ]
    const read = await f.execute(await f.model(rows))
    assert.equal(read.isError, false)
    assert.equal(read.value.items[0].revision, revision)
    const editCall = await f.model(); synthetic(editCall)
    assert.deepEqual(JSON.parse(editCall.arguments), rows[1].action.args, 'CAS argument remains exactly as authored')
    const edited = await f.execute(editCall)
    assert.equal(edited.value.status, 'ok')
    assert.equal(edited.meta.forgeEvidence.committed, true)
    assert.equal(readFileSync(file, 'utf8'), after)
    const verifyCall = await f.model(); synthetic(verifyCall)
    const verified = await f.execute(verifyCall)
    assert.equal(verified.value.items[0].revision, hash(after))
    assert.equal(verified.value.items[0].text, '1: export const value = 2;\n2: ')
    assert.equal(await f.model(), undefined)
    assert.equal(f.counts.forwarded, 2, 'one author response and one final model callback')
    assert.ok(f.counts.locks > 0 && f.counts.observations >= 3)
    assert.equal(verifyCertificates(f.events), 2)
  } finally { f.close() }
})

test('NG business guards distinguish committed edits, ambiguity, previews and partial reads', async () => {
  const f = fixture('business-guards')
  try {
    writeFileSync(path.join(f.root, 'amb.txt'), 'same\nsame\n')
    writeFileSync(path.join(f.root, 'sample.ts'), 'const value = 1;\n')
    const followup = { action: action('forge_read', { path: 'sample.ts' }), accept: complete }
    const cases = [
      { args: { path: 'amb.txt', steps: [{ find: 'same', replaceWith: 'chosen' }], reason: 'ambiguity' }, expected: 'ticket', accept: committed, proceeds: false },
      { args: { path: 'amb.txt', dryRun: true, steps: [{ find: 'same', replaceWith: 'chosen' }] }, expected: 'ambiguous', accept: committed, proceeds: false },
      { args: { path: 'sample.ts', dryRun: true, steps: [{ find: 'const value = 1;', replaceWith: 'const value = 2;' }] }, expected: 'preview', accept: committed, proceeds: false },
      { args: { path: 'sample.ts', dryRun: true, steps: [{ find: 'const value = 1;', replaceWith: 'const value = 2;' }] }, expected: 'preview', accept: [check(['value', 'status'], 'preview')], proceeds: true },
    ]
    for (const scenario of cases) {
      f.reset()
      // A real read establishes the write observation before authoring the edit.
      const preRead = await f.model([{ action: action('forge_read', { path: scenario.args.path }), accept: complete }, followup])
      await f.execute(preRead)
      f.reset()
      const authors = f.events.filter(event => event.type === 'author').length
      const root = await f.execute(await f.model([{ action: action('forge_edit', scenario.args), accept: scenario.accept }, followup]))
      assert.equal(f.events.filter(event => event.type === 'author').length, authors + 1, 'the negative path starts from an admitted graph')
      assert.equal(root.isError, false)
      assert.equal(root.value.status, scenario.expected)
      const next = await f.model()
      if (scenario.proceeds) { synthetic(next); await f.execute(next) }
      else {
        assert.equal(next, undefined)
        assert.equal(f.events.filter(event => event.type === 'invalidate').at(-1).reason, 'result-not-accepted')
      }
    }
    assert.equal(readFileSync(path.join(f.root, 'amb.txt'), 'utf8'), 'same\nsame\n')
    assert.equal(readFileSync(path.join(f.root, 'sample.ts'), 'utf8'), 'const value = 1;\n')
    f.reset()
    const authors = f.events.filter(event => event.type === 'author').length
    const partial = await f.execute(await f.model([
      { action: action('forge_read', { files: [{ path: 'sample.ts' }, { path: 'missing.ts' }] }), accept: successfulBatch }, followup,
    ]))
    assert.equal(f.events.filter(event => event.type === 'author').length, authors + 1)
    assert.equal(partial.isError, false)
    assert.equal(partial.value.complete, true)
    assert.equal(partial.value.failed, 1)
    assert.equal(partial.value.successComplete, false)
    assert.equal(await f.model(), undefined)
    assert.equal(f.events.filter(event => event.type === 'invalidate').at(-1).reason, 'result-not-accepted')
  } finally { f.close() }
})

test('read dedup preserves real values and HarnessMM observes the finalized NG receipt', async () => {
  const f = fixture('dedup', { deduplicate: true })
  try {
    const source = 'export const stable = true;\n' + '// source evidence stays visible\n'.repeat(80)
    writeFileSync(path.join(f.root, 'sample.ts'), source)
    const read = { action: action('forge_read', { path: 'sample.ts' }), accept: [check(['value', 'items', 0, 'revision'], hash(source))] }
    const first = await f.execute(await f.model([read, read]))
    const call = await f.model(); synthetic(call)
    const repeated = await f.execute(call)
    assert.match(repeated.content[0].text, /^\[Unchanged read;/)
    assert.ok(repeated.content[0].text.length < first.content[0].text.length)
    assert.deepEqual(repeated.value, first.value)
    assert.equal(repeated.value.items[0].text.split('\n').map(line => line.replace(/^\d+: /, '')).join('\n'), source)
    assert.equal(f.counts.executions, 2, 'both reads still execute the real NG tool and sidecar')
    assert.equal(f.counts.observations, 2)
    const receipt = f.events.find(event => event.type === 'receipt' && event.receipt.callId === call.id).receipt
    assert.deepEqual(receipt.result.value, repeated.value)
    assert.deepEqual(receipt.result.content, repeated.content, 'scheduler consumes the post-finalization result')
    assert.equal(verifyCertificates(f.events), 1)
  } finally { f.close() }
})

test('disabled author hints stay absent; governed surface changes invalidate a live graph', async () => {
  const f = fixture('govern', { enabled: false })
  try {
    assert.doesNotMatch(JSON.stringify(f.surface()), /forge_edg/)
    assert.equal(f.sections.size, 0)
    f.setEnabled(true)
    assert.deepEqual([...f.sections], [['forge-harnessmm', AUTHOR_INSTRUCTIONS]])
    f.setEnabled(false)
    assert.equal(f.sections.size, 0)
    f.setEnabled(true)
    assert.equal(f.sections.size, 1)
    writeFileSync(path.join(f.root, 'sample.ts'), 'const governance = true;\n')
    assert.equal(f.surface().some(tool => tool.name === 'forge_history'), false)
    const rows = [
      { action: action('forge_govern', { action: 'discover' }), accept: [check(['isError'], false)] },
      { action: action('forge_read', { path: 'sample.ts' }), accept: complete },
    ]
    const discovered = await f.execute(await f.model(rows))
    assert.equal(discovered.isError, false)
    assert.equal(f.surface().some(tool => tool.name === 'forge_history'), true, 'the real govern tool admits its conditional pack')
    assert.equal(await f.model(), undefined)
    assert.equal(f.counts.forwarded, 2)
    assert.equal(f.counts.executions, 1)
    assert.ok(f.events.some(event => event.type === 'invalidate' && event.reason === 'cancelled-pending-or-surface-changed'))
    assert.equal(verifyCertificates(f.events), 0)
  } finally { f.close() }
})

after(() => {
  sidecar.dispose()
  if (priorData === undefined) delete process.env.DSH_FORGE_DATA_DIR
  else process.env.DSH_FORGE_DATA_DIR = priorData
  assert.equal(path.dirname(path.resolve(base)), path.resolve(tmpdir()))
  assert.ok(path.basename(base).startsWith('forge-ng-harnessmm-'))
  rmSync(base, { recursive: true, force: true })
})
