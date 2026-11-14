import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { pathToFileURL } from 'node:url'
import { createHash } from 'node:crypto'
import { createEditTool } from '../../src/tools-edit.ts'
import { createFileTool } from '../../src/tools-files.ts'
import { createExecutionGuard } from '../../src/execution.ts'
import { defineForgeTool } from '../../src/host.ts'

export const digest = bytes => createHash('sha256').update(bytes).digest('hex')
export const originalSource = 'export function sum(a,b) { return a-b }\n'
export const fixedSource = 'export function sum(a,b) { return a+b }\n'

/** Mount the actual installed SDK, Node PTC worker, filesystem and subprocess implementations. */
export async function createHarness(modules, scenario = 'success') {
  const load = (name, file = 'index') => import(pathToFileURL(path.join(modules, name, 'lib', `${file}.js`)))
  const [{ Context }, { ToolsService, defineTool }, { NativeToolExecutor }, { PtcExecutor }, { NodePtcRuntime }, { LocalSubprocessRuntime }, { SandboxedFileSystem }, { LocalSandboxProvider }, observationPolicy] = await Promise.all([
    load('cordis'), load('dsh-tools'), load('dsh-tool-executor-native'), load('dsh-tool-executor-ptc'),
    load('dsh-ptc-runtime-node'), load('dsh-subprocess-local'), load('dsh-fs-sandbox'), load('dsh-sandbox-local'), load('dsh-fs-observation-policy'),
  ])
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'forge-continuation-')), workspace = path.join(root, 'work')
  fs.mkdirSync(workspace)
  const data = process.env.DSH_FORGE_DATA_DIR
  process.env.DSH_FORGE_DATA_DIR = path.join(root, 'private')
  fs.writeFileSync(path.join(workspace, 'sum.mjs'), scenario === 'ambiguous' ? originalSource + '// return a-b\n' : originalSource)
  fs.writeFileSync(path.join(workspace, 'sum.test.mjs'), `import assert from 'node:assert/strict';\nimport {sum} from './sum.mjs';\nassert.equal(sum(4,2),${scenario === 'test-fails' ? 7 : 6});\n`)
  if (scenario === 'build-fails') fs.writeFileSync(path.join(workspace, 'bad.mjs'), 'export function broken(\n')
  const ctx = new Context(), events = [], actions = [], forks = [], controller = new AbortController()
  let factory, disposed = false, sequence = 0
  const dispose = async () => {
    if (disposed) return
    disposed = true
    controller.abort(new Error('fixture disposed'))
    factory?.dispose()
    for (const fork of forks.reverse()) await fork.dispose()
    if (data === undefined) delete process.env.DSH_FORGE_DATA_DIR
    else process.env.DSH_FORGE_DATA_DIR = data
    const resolved = path.resolve(root)
    assert.equal(path.dirname(resolved), path.resolve(os.tmpdir()))
    assert.ok(path.basename(resolved).startsWith('forge-continuation-'))
    fs.rmSync(resolved, { recursive: true, force: true })
  }
  try {
  const mode = scenario === 'read-only' ? 'read-only' : 'danger-full-access'
  const policy = { defaultMode: mode, resolve: () => ({ mode, workspaceRoot: workspace }) }
  ctx.provide('sandboxPolicy', policy)
  ctx.provide('systemPrompt', { tools() {}, section() { return () => {} }, getSectionOrder() { return 5000 } })
  ctx.provide('workingDirectory', { ensure: async () => workspace })
  for (const [plugin, config] of [[ToolsService, {}], [SandboxedFileSystem, { cwd: workspace }], [LocalSubprocessRuntime, {}], [LocalSandboxProvider, {}], [NodePtcRuntime, { timeoutMs: 15000, maxTimeoutMs: 20000, maxOutputBytes: 1024 * 1024 }]]) forks.push(ctx.plugin(plugin, config))
  forks.push(ctx.plugin(observationPolicy))
  const ready = Promise.withResolvers()
  forks.push(ctx.plugin({ name: 'continuation-fixture', inject: ['tools', 'fs', 'subprocess', 'ptcRuntime', 'sandboxPolicy', 'systemPrompt', 'workingDirectory'],
    *apply(host) { ready.resolve(host) },
  }))
  const startupTimeout = setTimeout(() => ready.reject(new Error('installed host services did not mount')), 10000)
  let host
  try { host = await ready.promise } finally { clearTimeout(startupTimeout) }
  const agent = { ctx: host, session: { id: 'pilot', header: { id: 'pilot', cwd: workspace }, append(type, value, intent) { const row = { seq: ++sequence, type, value, ...(intent ? { intent } : {}) }; events.push(row); return row } } }
  factory = createEditTool({ get() { throw new Error('fixture must not create a retrieval index') } }, { get: name => host.get(name) })
  const guard = createExecutionGuard(host.fs, host, policy)
  host.tools.register(defineForgeTool(factory, guard, { fs: host.fs, events: host }))
  host.tools.register(defineForgeTool(createFileTool(), guard, { fs: host.fs, events: host }))
  host.tools.register(defineTool({ name: 'pilot_check', description: 'Fixture-only: run the fixed local Node build or test; no model or network.',
    parameters: { kind: { type: 'string', enum: ['build', 'test'], required: true } },
    output: { schema: { type: 'object', additionalProperties: false, properties: { exitCode: { type: 'integer', required: true }, stdout: { type: 'string', required: true }, stderr: { type: 'string', required: true } } }, render: (_args, value) => [{ type: 'text', text: JSON.stringify(value) }] },
    isConcurrencySafe: () => false,
    async execute({ kind }, exec) {
      const argv = [process.execPath, ...(kind === 'build' ? ['--check', scenario === 'build-fails' ? 'bad.mjs' : 'sum.mjs'] : ['sum.test.mjs'])]
      const handle = host.subprocess.spawn({ argv, cwd: workspace, signal: exec.signal, graceMs: 500,
        env: {}, stdio: { stdin: { data: '' }, stdout: { maxBytes: 65536 }, stderr: { maxBytes: 65536 } } })
      const result = await handle.done
      await handle.waitForExit?.()
      return { exitCode: result.exitCode ?? -1, stdout: handle.collected.stdout?.readFrom(0).text ?? '', stderr: handle.collected.stderr?.readFrom(0).text ?? '' }
    },
  }))
  if (scenario === 'tool-denied') host.tools.guard(exec => exec.name === 'pilot_check' ? 'fixture policy denial' : undefined)
  host.on('tools/execute', async (exec, next) => {
    if (exec.name !== 'run_code') actions.push({ name: exec.name, args: structuredClone(exec.arguments) })
    const result = await next()
    if (exec.name === 'ff_edit' && result.value?.status === 'applied') {
      if (scenario === 'drift') fs.appendFileSync(path.join(workspace, 'sum.mjs'), '// external change\n')
      if (scenario === 'cancel') controller.abort(new Error('fixture user cancellation'))
      if (scenario === 'after-write-error') throw new Error('fixture failed after an actual write')
    }
    return result
  })
  const native = new NativeToolExecutor(host), ptc = new PtcExecutor(host, { maxParallelSubCalls: 1 })
  let calls = 0
  const topCalls = []
  const execute = async (executor, name, args) => {
    const id = `pilot-${++calls}`
    topCalls.push({ name, args: structuredClone(args) })
    const batch = await executor.execute({ calls: [{ type: 'tool-call', id, name, arguments: JSON.stringify(args) }], agent, log: { turn: 1, step: calls }, signal: controller.signal })
    assert.equal(batch.results.length, 1)
    const result = batch.results[0].result
    topCalls.at(-1).result = result
    return result
  }
  return { root, workspace, host, agent, events, actions, topCalls, controller, native, ptc,
    initialSourceHash: digest(scenario === 'ambiguous' ? originalSource + '// return a-b\n' : originalSource),
    sourceHash: () => digest(fs.readFileSync(path.join(workspace, 'sum.mjs'))),
    async nativeCall(name, args) {
      const result = await execute(native, name, args)
      if (result.isError) throw new Error(result.error?.message ?? result.content.map(x => x.text ?? '').join('\n'))
      return result.value
    },
    ptcCall: args => execute(ptc, 'run_code', args),
    dispose,
  }
  } catch (error) { await dispose(); throw error }
}
