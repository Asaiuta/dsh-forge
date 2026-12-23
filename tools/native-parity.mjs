/** Replay paired tool workflows on the same frozen text corpus, without a model or user histories. */
import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { parseArgs } from 'node:util'
import { ToolRuntime } from '@deepseek-ai/dsh-tools'
import { apply as mountForge } from '../src-ng/index.ts'
import { Sidecar } from '../src/sidecar.ts'
import { createNativeParityHost } from './native-parity-host.mjs'
import { createMeter } from './native-parity-accounting.mjs'

import { cases, fixture } from './native-parity-cases.mjs'

const SOURCE_FILES = [
  'src-ng/index.ts', 'src-ng/tools.ts', 'src-ng/tools-edit.ts', 'src-ng/tools-file-ops.ts',
  'src-ng/requests.ts', 'src-ng/host.ts', 'src-ng/read-dedup.ts', 'src-ng/guidance.ts',
  'src-ng/model-content.ts', 'src-ng/revision-refs.ts', 'src-ng/query-render.ts', 'src-ng/discovery.ts',
  'rust_indexer/src/query.rs', 'rust_indexer/src/query_contract.rs', 'rust_indexer/src/query_read.rs',
  'rust_indexer/src/read_v2.rs', 'rust_indexer/src/search_v2.rs', 'rust_indexer/src/symbols_v2.rs',
  'rust_indexer/src/edit_tool.rs', 'rust_indexer/src/fileops.rs',
  'tools/native-parity.mjs', 'tools/native-parity-cases.mjs', 'tools/native-parity-host.mjs', 'tools/native-parity-accounting.mjs',
]
const digest = bytes => createHash('sha256').update(bytes).digest('hex')
const sourceSha256 = digest(SOURCE_FILES.map(file => `${file}\\0${readFileSync(file, 'utf8')}`).join('\\0'))
async function forgeHost(root, exe) {
  const definitions = [], sections = [], disposers = [], observed = new Map()
  const fs = {
    async resolve(file, { cwd } = {}) {
      const key = path.resolve(cwd ?? root, file)
      assert.ok(key === root || key.startsWith(root + path.sep), 'fixture target escaped the workspace')
      return { targetKey: key, displayPath: key }
    },
    processPath: target => target.displayPath,
    processPathFromHostPath: file => file,
    async stat(target) {
      if (!existsSync(target.displayPath)) return undefined
      const bytes = readFileSync(target.displayPath)
      return { type: 'file', size: bytes.length, version: digest(bytes) }
    },
    withLock: (_key, operation) => operation(), // This arm submits writes sequentially.
  }
  const host = {
    fs,
    tools: { register(tool) { definitions.push(tool) } },
    commands: { register() {} },
    systemPrompt: { section(section) { sections.push(section) } },
    async waterfall(_event, target) {
      return observed.has(target.targetKey)
        ? { kind: 'replaceIfVersion', version: observed.get(target.targetKey) }
        : { kind: 'createIfAbsent' }
    },
    emit(_event, target, state) {
      if (state.kind === 'present') observed.set(target.targetKey, state.version)
      else observed.delete(target.targetKey)
    },
  }
  const runtime = Object.assign(Object.create(ToolRuntime.prototype), {
    canonicalResults: new WeakMap(), concludingExecutions: new WeakSet(),
  })
  try {
    for await (const dispose of mountForge(host, { sidecarPath: exe })) {
      if (typeof dispose === 'function') disposers.unshift(dispose)
    }
  } catch (error) {
    for (const dispose of disposers) await dispose()
    throw error
  }
  const agent = { id: 'parity', session: { header: { id: 'parity', cwd: root } } }
  return {
    definitions,
    guidance: sections.map(section => section.text).join('\n\n'),
    async call(name, args) {
      const tool = definitions.find(definition => definition.name === name)
      assert.ok(tool, `Forge tool not registered: ${name}`)
      const exec = { name, agent, arguments: args, token: Symbol(name), signal: AbortSignal.timeout(60_000) }
      const value = await tool.execute(args, exec)
      const result = runtime.createSuccessResult(exec, tool, value)
      assert.ok(!result.isError, `${name}: ${result.error?.message ?? 'tool failed'}`)
      return { text: result.content.map(part => part.text).join('\n'), value: result.value ?? value }
    },
    async close() { for (const dispose of disposers) await dispose() },
  }
}

const unmatched = [
  { operation: 'Symbol outline / definitions / references', forge: 'forge_query outline/symbols/refs', native: null, reason: 'grep cannot return an AST outline or prove a symbol definition; text candidate search is approximate.' },
  { operation: 'Symbol / line edits and ambiguity tickets', forge: 'forge_edit / forge_resolve', native: null, reason: 'Requires discovering anchors and handling ambiguity; no fixed one-call mapping.' },
  { operation: 'History, rollback and dependency trace', forge: 'forge_history / forge_rollback / forge_query graph', native: null, reason: 'No native counterpart in this file-tool surface.' },
  { operation: 'Fuzzy/multiline search, cursors and continuation', forge: 'forge_query search/read', native: null, reason: 'Must verify the same target set, context and completion path; no blanket mapping.' },
  { operation: 'Bash, document reads and file transfers', forge: 'forge_bash / forge_query read / forge_file', native: null, reason: 'No automatic shell-command or filesystem semantic equivalence.' },
]

async function runArm(test, arm, sandbox, options) {
  const root = path.join(sandbox, test.id, arm === 'forge' ? 'f' : 'n')
  for (const [file, text] of Object.entries(fixture)) {
    const target = path.join(root, file)
    mkdirSync(path.dirname(target), { recursive: true })
    writeFileSync(target, text)
  }
  const host = arm === 'forge'
    ? await forgeHost(root, options.exe)
    : await createNativeParityHost({ root, modules: options.modules })
  try {
    const guidance = typeof host.guidance === 'function' ? host.guidance() : host.guidance
    const meter = createMeter({ encoding: options.encoding, definitions: host.definitions, guidance, project: options.project, reuseDiscount: options.reuseDiscount })
    const turn = async (...plan) => {
      const calls = []
      for (const { name, args } of plan) calls.push({ name, args, ...await host.call(name, args) })
      meter.turn(calls.map(({ name, args, text }) => ({ name, args, text })))
      return calls
    }
    return { evidence: await test.run(arm, turn, root), metrics: meter.finish() }
  } finally {
    await host.close?.()
  }
}

function compactMetrics(metrics) {
  const { schemas, ...summary } = metrics
  return summary
}

const { values: args } = parseArgs({ options: {
  host: { type: 'string' }, modules: { type: 'string' }, exe: { type: 'string' },
  encoding: { type: 'string', default: 'o200k_base' }, 'reuse-discount': { type: 'string', default: '0' },
  case: { type: 'string', multiple: true }, json: { type: 'string' },
  help: { type: 'boolean' },
} })
if (args.help) {
  console.log('node --experimental-transform-types tools/native-parity.mjs [--host <extracted node_modules>] [--exe <forge-core>] [--case <id>] [--encoding o200k_base] [--reuse-discount 0..1] [--json <new report>]')
  console.log(`Cases: ${cases.map(test => test.id).join(', ')}`)
} else {
  const selected = args.case ? cases.filter(test => args.case.includes(test.id)) : cases
  assert.ok(selected.length && (!args.case || new Set(args.case).size === selected.length), 'unknown --case value')
  const encoding = args.encoding
  const reuseDiscount = Number(args['reuse-discount'])
  assert.ok(Number.isFinite(reuseDiscount) && reuseDiscount >= 0 && reuseDiscount <= 1, '--reuse-discount must be between 0 and 1')
  const exe = path.resolve(args.exe ?? Sidecar.defaultBinary())
  assert.ok(existsSync(exe), `forge-core binary missing: ${exe}`)
  const binarySha256 = digest(readFileSync(exe))
  const { getEncoding } = await import('js-tiktoken')
  const sandbox = mkdtempSync(path.join(tmpdir(), 'forge-native-parity-'))
  const previousData = process.env.DSH_FORGE_DATA_DIR
  process.env.DSH_FORGE_DATA_DIR = path.join(sandbox, 'ledger')
  try {
    const projectorHost = await createNativeParityHost({ root: path.join(sandbox, 'projector'), modules: args.host ?? args.modules })
    const project = projectorHost.project
    const nativeSurface = { surface: projectorHost.surface, pwsh: { status: projectorHost.pwsh.status }, guidanceTokens: getEncoding(encoding).encode(projectorHost.guidance()).length }
    await projectorHost.close()
    const comparisons = []
    for (const test of selected) {
      const common = { ...args, modules: args.host ?? args.modules, exe, encoding: getEncoding(encoding), project, reuseDiscount }
      const forge = await runArm(test, 'forge', sandbox, common)
      const native = await runArm(test, 'native', sandbox, common)
      assert.deepEqual(native.evidence, forge.evidence, `${test.id}: final evidence or file state diverged`)
      comparisons.push({ id: test.id, cohort: test.cohort, note: test.note, verified: true,
        forge: compactMetrics(forge.metrics), native: compactMetrics(native.metrics) })
    }
    const report = { series: 'native-tool-parity', encoding, reuseDiscount, fixtureSha256: digest(JSON.stringify(fixture)), sourceFiles: SOURCE_FILES,
      sourceSha256, binarySha256, nativeSurface,
      scope: 'Actual execute/render on isolated temporary workspaces. Tool turns are scripted, not inferred model turns. No session history or provider billing.', comparisons, unmatched }
    if (args.json) writeFileSync(path.resolve(args.json), `${JSON.stringify(report, null, 2)}\n`, { flag: 'wx' })
    console.log(JSON.stringify(report, null, 2))
  } finally {
    if (previousData === undefined) delete process.env.DSH_FORGE_DATA_DIR
    else process.env.DSH_FORGE_DATA_DIR = previousData
    rmSync(sandbox, { recursive: true, force: true })
  }
}


