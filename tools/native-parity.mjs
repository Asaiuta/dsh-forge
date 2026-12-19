/** Replay paired tool workflows on the same frozen text corpus, without a model or user histories. */
import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { parseArgs } from 'node:util'
import { ToolRuntime } from '@deepseek-ai/dsh-tools'
import { apply as mountForge } from '../src-ng/index.ts'
import { Sidecar } from '../src-ng/sidecar.ts'
import { createNativeParityHost } from './native-parity-host.mjs'
import { createMeter } from './native-parity-accounting.mjs'

const fixture = Object.freeze({
  'src/a.ts': 'export const start = true;\n// before alpha\nexport const theme = "alpha";\n// after alpha\nexport const level = 1;\n',
  'src/b.ts': 'export const startB = true;\n// before beta\nexport const theme = "beta";\n// after beta\nexport const levelB = 2;\n',
  'src/c.ts': 'export function shape() {\n  return "circle";\n}\n',
  'config/a.txt': 'theme=old\nfeature=1\ntheme=old\n',
  'config/b.txt': 'theme=old\nfeature=2\n',
  'config/unrelated.md': 'theme=old\n',
})
const SOURCE_FILES = [
  'src-ng/index.ts', 'src-ng/tools.ts', 'src-ng/tools-edit.ts', 'src-ng/tools-file-ops.ts',
  'src-ng/requests.ts', 'src-ng/host.ts', 'src-ng/read-dedup.ts', 'src-ng/guidance.ts',
  'rust_indexer/src/read_v2.rs', 'rust_indexer/src/search_v2.rs', 'rust_indexer/src/symbols_v2.rs',
  'rust_indexer/src/edit_tool.rs', 'rust_indexer/src/fileops.rs',
  'tools/native-parity.mjs', 'tools/native-parity-host.mjs', 'tools/native-parity-accounting.mjs',
]
const digest = bytes => createHash('sha256').update(bytes).digest('hex')
const sourceSha256 = digest(SOURCE_FILES.map(file => `${file}\\0${readFileSync(file, 'utf8')}`).join('\\0'))
const probe = (name, args) => ({ name, args })
const read = (arm, file, offset, limit) => arm === 'forge'
  ? probe('forge_read', { path: file, ...(offset === undefined ? {} : { offset, limit }) })
  : probe('read', { file_path: file, ...(offset === undefined ? {} : { offset, limit }) })
const rel = (root, file) => (path.isAbsolute(file) ? path.relative(root, file) : file).replaceAll('\\', '/')
const sorted = entries => [...entries].sort((a, b) => String(a).localeCompare(String(b), 'en'))
const literal = pattern => pattern.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')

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

const batchFiles = ['src/a.ts', 'src/b.ts', 'src/c.ts']
const configFiles = ['config/a.txt', 'config/b.txt']
const docRange = file => ({ path: file, startLine: 2, endLine: 4 })
const readWindow = value => value.lines.map(line => line.text).join('\n')
const printedLines = text => text.split('\n').filter(line => /^\d+: /.test(line)).map(line => line.replace(/^\d+: /, '')).join('\n')
function matches(arm, root, value) {
  return (arm === 'forge' ? value.items : value.matches).map(item => ({
    path: rel(root, item.path), line: item.lineNumber ?? item.line,
  }))
}

// Same end state is not the same guarantee. Multi-edit and replace remain a separate cohort.
const cases = [
  {
    id: 'read-range', cohort: 'same-evidence',
    async run(arm, turn) {
      const [call] = await turn(read(arm, 'src/a.ts', 2, 3))
      const text = arm === 'forge' ? printedLines(call.text) : readWindow(call.value)
      assert.equal(text, fixture['src/a.ts'].split('\n').slice(1, 4).join('\n'))
      return text
    },
  },
  {
    id: 'read-batch', cohort: 'same-evidence',
    async run(arm, turn) {
      const results = arm === 'forge'
        ? await turn(probe('forge_read', { files: batchFiles.map(docRange) }))
        : await turn(...batchFiles.map(file => read(arm, file, 2, 3)))
      const bodies = arm === 'forge' ? results[0].value.items.map(item => item.text.replace(/\n$/, '')) : results.map(call => readWindow(call.value))
      assert.deepEqual(bodies, batchFiles.map(file => fixture[file].trimEnd().split('\n').slice(1, 4).join('\n')))
      return bodies
    },
  },
  {
    id: 'path-glob', cohort: 'same-evidence',
    async run(arm, turn, root) {
      const [call] = await turn(arm === 'forge'
        ? probe('forge_search', { what: 'path', pattern: '**/*.ts', path: 'src' })
        : probe('glob', { pattern: '**/*.ts', path: 'src' }))
      const paths = sorted((arm === 'forge' ? call.value.items.map(item => item.path) : call.value.paths)
        .map(file => rel(root, file)))
      assert.deepEqual(paths, batchFiles)
      return paths
    },
  },
  {
    id: 'literal-or', cohort: 'same-evidence',
    async run(arm, turn, root) {
      const queries = ['theme = "alpha"', 'theme = "beta"']
      const [call] = await turn(arm === 'forge'
        ? probe('forge_search', { what: 'content', patterns: queries, path: 'src', glob: ['*.ts'] })
        : probe('grep', { pattern: queries.map(literal).join('|'), path: 'src', include: '*.ts' }))
      const rows = sorted(matches(arm, root, call.value).map(hit => `${hit.path}:${hit.line}`))
      assert.deepEqual(rows, ['src/a.ts:3', 'src/b.ts:3'])
      return rows
    },
  },
  {
    id: 'search-context', cohort: 'same-evidence',
    async run(arm, turn, root) {
      const query = 'export const theme'
      const [call] = await turn(arm === 'forge'
        ? probe('forge_search', { what: 'content', mode: 'plain', pattern: query, path: 'src', beforeContext: 1, afterContext: 1 })
        : probe('grep', { pattern: literal(query), path: 'src' }))
      const hits = matches(arm, root, call.value)
      assert.deepEqual(sorted(hits.map(hit => `${hit.path}:${hit.line}`)), ['src/a.ts:3', 'src/b.ts:3'])
      const bodies = arm === 'forge'
        ? call.value.items.map(item => [...item.context, { line: item.line, text: item.text }]
          .toSorted((a, b) => a.line - b.line).map(line => line.text).join('\n'))
        : (await turn(...hits.map(hit => read(arm, hit.path, hit.line - 1, 3)))).map(result => readWindow(result.value))
      const evidence = hits.map((hit, index) => [hit.path, bodies[index]]).toSorted((a, b) => a[0].localeCompare(b[0]))
      assert.deepEqual(evidence, batchFiles.slice(0, 2).map(file => [file, fixture[file].split('\n').slice(1, 4).join('\n')]))
      return evidence
    },
  },
  {
    id: 'create-file', cohort: 'same-outcome',
    note: 'Both create a new UTF-8 file. Native write also permits overwrite; Forge create defaults to no-clobber and records a ledger entry.',
    async run(arm, turn, root) {
      const file = 'src/new.ts', content = 'export const created = true;\n'
      await turn(arm === 'forge'
        ? probe('forge_file', { action: 'create', path: file, content, reason: 'Add a fixture source file' })
        : probe('write', { file_path: file, content }))
      const bytes = readFileSync(path.join(root, file), 'utf8')
      assert.equal(bytes, content)
      return digest(bytes)
    },
  },
  {
    id: 'edit-literal', cohort: 'same-outcome',
    note: 'Both observe first; only Forge echoes the read revision with the edit and records a ledger batch.',
    async run(arm, turn, root) {
      const file = 'src/a.ts', find = 'export const level = 1;', text = 'export const level = 3;'
      const [observation] = await turn(read(arm, file))
      await turn(arm === 'forge'
        ? probe('forge_edit', { files: [{ path: file, revision: observation.value.items[0].revision, steps: [{ find, text }] }], match: 'literal', reason: 'Change the level' })
        : probe('edit', { file_path: file, old_string: find, new_string: text }))
      const bytes = readFileSync(path.join(root, file), 'utf8')
      assert.equal(bytes, fixture[file].replace(find, text))
      return digest(bytes)
    },
  },
  {
    id: 'edit-batch', cohort: 'same-outcome',
    note: 'Disjoint anchors allow sequential native edits. The built-in has no multi-file transaction.',
    async run(arm, turn, root) {
      const edits = [
        { path: 'src/a.ts', steps: [{ find: 'start = true', text: 'start = false' }, { find: 'level = 1', text: 'level = 7' }] },
        { path: 'src/b.ts', steps: [{ find: 'levelB = 2', text: 'levelB = 8' }] },
      ]
      if (arm === 'forge') {
        const [observation] = await turn(probe('forge_read', { files: edits.map(file => ({ path: file.path })) }))
        await turn(probe('forge_edit', { files: edits.map((file, i) => ({ ...file, revision: observation.value.items[i].revision })), match: 'literal', reason: 'Update settings together' }))
      } else {
        await turn(...edits.map(file => read(arm, file.path)))
        await turn(...edits.flatMap(file => file.steps.map(({ find, text }) => probe('edit', { file_path: file.path, old_string: find, new_string: text }))))
      }
      return edits.map(file => {
        const bytes = readFileSync(path.join(root, file.path), 'utf8')
        assert.equal(bytes, file.steps.reduce((body, step) => body.replace(step.find, step.text), fixture[file.path]))
        return digest(bytes)
      })
    },
  },
  {
    id: 'replace-directory', cohort: 'same-outcome',
    note: 'Native grep + read + edit replaces the same literals; Forge occurrence limits and atomic all-file guard have no built-in counterpart.',
    async run(arm, turn, root) {
      const pattern = 'theme=old', replacement = 'theme=new'
      if (arm === 'forge') {
        await turn(probe('forge_read', { files: configFiles.map(file => ({ path: file })) }))
        await turn(probe('forge_replace', { path: 'config', glob: ['*.txt'], pattern, replacement, reason: 'Migrate themes' }))
      } else {
        const [discovery] = await turn(probe('grep', { path: 'config', include: '*.txt', pattern: literal(pattern) }))
        const paths = sorted(new Set(matches(arm, root, discovery.value).map(hit => hit.path)))
        assert.deepEqual(paths, configFiles)
        await turn(...paths.map(file => read(arm, file)))
        await turn(...paths.map(file => probe('edit', { file_path: file, old_string: pattern, new_string: replacement, replace_all: true })))
      }
      return [...configFiles, 'config/unrelated.md'].map(file => {
        const bytes = readFileSync(path.join(root, file), 'utf8')
        assert.equal(bytes, configFiles.includes(file) ? fixture[file].replaceAll(pattern, replacement) : fixture[file])
        return digest(bytes)
      })
    },
  },
]

const unmatched = [
  { operation: 'Symbol outline / definitions / references', forge: 'forge_symbols', native: null, reason: 'grep cannot return an AST outline or prove a symbol definition; text candidate search is approximate.' },
  { operation: 'Symbol / line edits and ambiguity tickets', forge: 'forge_edit_symbol / forge_edit_lines / forge_edit_choice', native: null, reason: 'Requires discovering anchors and handling ambiguity; no fixed one-call mapping.' },
  { operation: 'History, rollback and dependency trace', forge: 'forge_history / forge_rollback / forge_trace', native: null, reason: 'No native counterpart in this file-tool surface.' },
  { operation: 'Fuzzy/multiline search, cursors and continuation', forge: 'forge_search / forge_read', native: null, reason: 'Must verify the same target set, context and completion path; no blanket mapping.' },
  { operation: 'Bash, document reads and file transfers', forge: 'forge_bash / forge_read_document / forge_file', native: null, reason: 'No automatic shell-command or filesystem semantic equivalence.' },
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


