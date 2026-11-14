/** Real installed AgentLoop + executors; the only model is a local scripted adapter. */
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { pathToFileURL } from 'node:url'
import { Readable } from 'node:stream'
import { createEditTool } from '../../src/tools-edit.ts'
import { createReadFileTool } from '../../src/tools-read-file.ts'
import { createFileTool } from '../../src/tools-files.ts'
import { createExecutionGuard } from '../../src/execution.ts'
import { defineForgeTool } from '../../src/host.ts'
import { AUTHOR_INSTRUCTIONS, installHarness } from '../../src/harnessmm-plugin.ts'
import { fixturePlan, directCall } from '../../experiments/guarded-continuation/fixture.mjs'
import { canonical, hash } from '../../src/harnessmm-graph.ts'
import { createConfigHandler } from '../../lib/http-plugin.js'

export async function runHost({ modules, mode, enabled, scenario = 'success', staged = false, selector = 'abstain', selectorReply = '{"id":"build"}', selectorSupportsOff = true, mountEntry = false, linkedProfile, admissionThresholdTokens }) {
  const load = name => import(pathToFileURL(path.join(modules, name, 'lib/index.js')))
  const [cordis, sdk, tools, prompts, agents, sessions, projections, loops, native, ptc, runtime, subprocess, filesystem, sandbox, policyPlugin] = await Promise.all([
    'cordis', 'dsh-llm', 'dsh-tools', 'dsh-system-prompt', 'dsh-agent', 'dsh-session', 'dsh-session-projection', 'dsh-agent-loop',
    'dsh-tool-executor-native', 'dsh-tool-executor-ptc', 'dsh-ptc-runtime-node', 'dsh-subprocess-local', 'dsh-fs-sandbox', 'dsh-sandbox-local', 'dsh-fs-observation-policy',
  ].map(load))
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'forge-harnessmm-')), workspace = path.join(root, 'work')
  fs.mkdirSync(workspace)
  const previousData = process.env.DSH_FORGE_DATA_DIR
  process.env.DSH_FORGE_DATA_DIR = path.join(root, 'data')
  fs.writeFileSync(path.join(workspace, 'sum.mjs'), 'export function sum(a,b) { return a-b }\n')
  fs.writeFileSync(path.join(workspace, 'sum.test.mjs'), `import assert from 'node:assert/strict'; import {sum} from './sum.mjs'; assert.equal(sum(4,2),${scenario === 'test-fails' ? 7 : 6});\n`)
  if (scenario === 'build-fails') fs.writeFileSync(path.join(workspace, 'bad.mjs'), 'export function broken(\n')
  const ctx = new cordis.Context(), forks = [], audit = [], physical = [], actions = [], results = [], errors = [], checksStarted = [], harnessTransitions = []
  let host, agent, disposeHarness, edit
  try {
    const sandboxMode = scenario === 'read-only' ? 'read-only' : 'danger-full-access'
    const policy = { defaultMode: sandboxMode, resolve: () => ({ mode: sandboxMode, workspaceRoot: workspace }) }
    ctx.provide('sandboxPolicy', policy)
    ctx.provide('workingDirectory', { ensure: async () => workspace })
    const plugins = [[prompts.SystemPrompt, { includeRuntimeContext: false }], [tools.ToolsService, {}], [sdk.LlmRuntime, {}],
      [agents.AgentRegistry, {}], [sessions.SessionStore, {}], [projections.SessionProjectionRegistry, {}],
      [filesystem.SandboxedFileSystem, { cwd: workspace }], [subprocess.LocalSubprocessRuntime, {}], [sandbox.LocalSandboxProvider, {}],
      [runtime.NodePtcRuntime, { timeoutMs: 15000, maxTimeoutMs: 20000, maxOutputBytes: 1024 * 1024 }], [policyPlugin, {}],
      [loops.AgentLoop, {}]]
    for (const [plugin, config] of plugins) forks.push(ctx.plugin(plugin, config))
    const ready = Promise.withResolvers()
    forks.push(ctx.plugin({ name: 'harnessmm-test', inject: ['llm', 'agents', 'agentLoop', 'tools', 'fs', 'subprocess', 'ptcRuntime', 'systemPrompt'],
      *apply(value) { ready.resolve(value) } }))
    const timeout = setTimeout(() => ready.reject(new Error('real AgentLoop services failed to mount')), 10000)
    try { host = await ready.promise } finally { clearTimeout(timeout) }
    host.systemPrompt.section({ name: 'fixture-policy', order: 0, text: 'Preserve the public API.' })
    host.systemPrompt.section({ name: 'fixture-late-section', order: 1000000, text: 'Use local verification only.' })
    if (scenario === 'branch') host.systemPrompt.context({ name: 'fixture-runtime', order: 0, required: true, text: 'Fixture runtime-context: retain original task constraints.' })
    edit = createEditTool({ get() { throw new Error('fixture must not start an index') } }, { get: name => host.get(name) })
    const guard = createExecutionGuard(host.fs, host, policy)
    host.tools.register(defineForgeTool(edit, guard, { fs: host.fs, events: host }))
    host.tools.register(defineForgeTool(createReadFileTool(), guard, { fs: host.fs, events: host }))
    host.tools.register(defineForgeTool(createFileTool(), guard, { fs: host.fs, events: host }))
    host.tools.register(tools.defineTool({ name: 'pilot_check', description: 'Offline fixture build/test.', parameters: { kind: { type: 'string', enum: ['build', 'test'], required: true } },
      output: { schema: { type: 'object', additionalProperties: false, properties: { exitCode: { type: 'integer', required: true } } }, render: (_a, v) => [{ type: 'text', text: JSON.stringify(v) }] },
      isConcurrencySafe: () => false,
      async execute({ kind }, exec) {
        checksStarted.push(kind)
        const handle = host.subprocess.spawn({ argv: [process.execPath, ...(kind === 'build' ? ['--check', scenario === 'build-fails' ? 'bad.mjs' : 'sum.mjs'] : ['sum.test.mjs'])], cwd: workspace,
          signal: exec.signal, graceMs: 500, env: {}, stdio: { stdin: { data: '' }, stdout: { maxBytes: 1024 }, stderr: { maxBytes: 1024 } } })
        const result = await handle.done; await handle.waitForExit?.(); return { exitCode: result.exitCode ?? -1 }
      } }))
    host.tools.setExecutor(mode === 'native' ? new native.NativeToolExecutor(host) : new ptc.PtcExecutor(host, { maxParallelSubCalls: 1 }))
    const basePrompt = prompts.renderPrompt(await host.systemPrompt.assemble())
    if (scenario === 'denied') host.tools.guard(exec => exec.name === 'pilot_check' ? 'fixture denial' : undefined)
    if (scenario === 'late-drift') host.on('tools/pre-execute', async (exec, next) => {
      const gate = await next()
      if (exec.parent === undefined && (exec.name === 'pilot_check' || exec.name === 'run_code' && exec.arguments.code.includes('pilot_check'))) {
        fs.appendFileSync(path.join(workspace, 'sum.mjs'), '// changed while awaiting dispatch\n')
      }
      return gate
    })
    host.on('tools/execute', async (exec, next) => {
      if (exec.name !== 'run_code') actions.push({ name: exec.name, args: structuredClone(exec.arguments) })
      const result = await next()
      if (exec.name === 'ff_edit' && result.value?.status === 'applied') {
        if (scenario === 'drift') fs.appendFileSync(path.join(workspace, 'sum.mjs'), '// changed externally\n')
        if (scenario === 'cancel') exec.agent.cancel({ kind: 'user' })
        if (scenario === 'after-write-error') throw new Error('fixture error after completed write')
        if (scenario === 'steer') exec.agent.steer(sdk.createUserMessage({ source: { kind: 'user-rpc', requestId: 'fixture-steer' }, content: [{ type: 'text', text: 'Stop this plan and report the current state.' }] }))
        if (scenario === 'side-call') {
          for await (const _ of host.llm.stream({ provider: 'offline-script', model: 'fixed-responses', sessionId: exec.agent.session.id, signal: exec.signal,
            messages: [sdk.createUserMessage({ source: { kind: 'user-rpc', requestId: 'side' }, content: [{ type: 'text', text: 'Unmarked auxiliary call.' }] })] })) {}
        }
      }
      return result
    })
    host.on('tools/result', (exec, result) => { if (exec.parent === undefined) results.push({ callId: exec.callId, name: exec.name, result }) })
    host.on('agent/error', payload => errors.push(String(payload.error?.stack ?? payload.error)))
    if (scenario === 'compaction') {
      // Publish a durable checkpoint before request admission; SDK requests
      // are frozen. Isolate scheduling from the summarizer implementation.
      let published = false
      host.on('agent/pre-step', async (step, next) => {
        if (!published && results.some(result => result.name === 'ff_edit')) {
          published = true
          step.agent.session.append('user/message', sdk.createUserMessage({ source: { kind: 'compact-checkpoint', compactionId: 'fixture-compaction' },
            content: [{ type: 'text', text: 'Historical edit completed; re-read current state before continuing.' }] }), { surfaceOp: 'append' })
        }
        return next()
      })
    }
    if (enabled && mountEntry) {
      fs.writeFileSync(path.join(root, 'package.json'), '{"type":"module"}\n')
      fs.cpSync(new URL('../../lib', import.meta.url), path.join(root, 'lib'), { recursive: true })
      if (linkedProfile) {
        const { installLinkedResolution } = await import('./harnessmm-link.mjs')
        forks.push(await installLinkedResolution(ctx, modules, root, linkedProfile))
      } else fs.symlinkSync(path.dirname(modules), path.join(root, 'node_modules'), 'junction')
      const built = await import(pathToFileURL(path.join(root, 'lib/harnessmm-plugin.js')))
      let scheduler
      const mount = async config => {
        if (scheduler) await scheduler.dispose()
        scheduler = host.plugin(built, config)
        forks.push(scheduler)
        await scheduler
      }
      let entries = [
        { options: { id: 'dsh-forge-ng', name: 'dsh-forge-ng', config: { surface: 'full' } } },
        { options: { id: 'dsh-forge-ng-harnessmm', name: 'dsh-forge-ng/harnessmm', config: { enabled: false, selector } } },
      ]
      const forgeEntry = entries[0]
      const handler = createConfigHandler(() => ({
        entries: () => entries,
        async edit(entry, change) {
          assert.equal(entry.options.id, 'dsh-forge-ng-harnessmm')
          const config = change(entry.options.config, {})
          await mount(config) // Real Cordis lifecycle, local persistence seam.
          entries = entries.map(row => row === entry ? { options: { ...row.options, config } } : row)
        },
      }), () => host.get('forgeHarnessmm')?.active === true)
      await mount(entries[1].options.config)
      const verifySelectorSaves = async desiredEnabled => {
        for (const desiredSelector of [selector === 'model' ? 'abstain' : 'model', selector]) {
          for (const method of ['POST', 'GET']) {
            const req = Readable.from(method === 'POST' ? [Buffer.from(JSON.stringify({ harnessmmSelector: desiredSelector }))] : [])
            req.method = method
            let status, payload
            await handler(req, { writeHead(value) { status = value }, end(value) { payload = JSON.parse(value) } })
            assert.equal(status, 200, JSON.stringify(payload))
            assert.equal(payload.state.harnessmmSelector, desiredSelector)
            assert.equal(payload.state.harnessmmEnabled, desiredEnabled)
            assert.equal(payload.state.harnessmmActive, desiredEnabled)
            assert.equal(entries[0], forgeEntry, 'selector autosave never remounts the Forge tool row')
            assert.deepEqual(entries[1].options.config, { enabled: desiredEnabled, selector: desiredSelector })
            const assembly = await host.systemPrompt.assemble()
            assert.equal(prompts.renderPrompt(assembly), desiredEnabled ? basePrompt + '\n\n' + AUTHOR_INSTRUCTIONS : basePrompt, 'selector autosave preserves the pre-existing system prefix')
            assert.equal(assembly.sections.filter(section => section.name === 'forge-harnessmm').length, desiredEnabled ? 1 : 0, 'selector remount never duplicates author instructions')
          }
        }
      }
      await verifySelectorSaves(false)
      for (const desired of [false, true, false, true]) {
        const req = Readable.from([Buffer.from(JSON.stringify({ harnessmmEnabled: desired }))])
        req.method = 'POST'
        let status, payload
        await handler(req, { writeHead(value) { status = value }, end(value) { payload = JSON.parse(value) } })
        assert.equal(status, 200, JSON.stringify(payload))
        assert.equal(payload.state.harnessmmEnabled, desired)
        assert.equal(payload.state.harnessmmActive, desired)
        assert.equal(entries[0], forgeEntry, 'quick toggle never remounts the Forge tool row')
        const assembly = await host.systemPrompt.assemble()
        assert.equal(prompts.renderPrompt(assembly), desired ? basePrompt + '\n\n' + AUTHOR_INSTRUCTIONS : basePrompt, 'toggle preserves the rendered pre-existing system prefix')
        const sections = assembly.sections.filter(section => section.name === 'forge-harnessmm')
        assert.equal(sections.length, desired ? 1 : 0, 'author prompt is installed exactly once and removed on disable')
        harnessTransitions.push({ enabled: desired, active: payload.state.harnessmmActive, authorSections: sections.length })
      }
      await verifySelectorSaves(true)
    } else if (enabled) disposeHarness = installHarness(host, { enabled, selector, ...(admissionThresholdTokens !== undefined ? { admissionThresholdTokens } : {}) }, sdk, () => ({ audit: event => audit.push(event), close() {} }))
    assert.equal(prompts.renderPrompt(await host.systemPrompt.assemble()), enabled ? basePrompt + '\n\n' + AUTHOR_INSTRUCTIONS : basePrompt)
    const plan = fixturePlan()
    const rows = plan.nodes.map(n => ({ id: n.id, action: { name: n.tool, args: n.args }, accept: [{ path: ['value', ...n.accept.field], equals: n.accept.equals }], watches: n.watch ?? [] }))
    if (mode === 'ptc') for (const row of rows) {
      const inner = row.action
      row.action = { name: 'run_code', args: { code: `return await tools.${inner.name}(${JSON.stringify(inner.args)});`, description: `Fixture ${row.id}` } }
      row.accept[0].path.splice(1, 0, 'result')
    }
    const graph = { version: 1, root: { action: rows[0].action, accept: rows[0].accept }, nodes: rows.slice(1).map((row, i) => ({ ...row,
      after: [i === 0 ? 'root' : rows[i].id], when: [{ node: i === 0 ? 'root' : rows[i].id, ...rows[i].accept[0] }] })) }
    if (scenario === 'branch') graph.nodes[2] = { ...graph.nodes[2], after: ['edit'], when: [{ node: 'edit', ...rows[1].accept[0] }] }
    let mainCalls = 0
    const adapter = new class extends sdk.LlmAdapter {
      async resolveModel(provider, model) {
        return { provider, id: model, name: model, ...(selectorSupportsOff ? {
          reasoning: { efforts: [{ id: 'off', name: 'Off' }, { id: 'max', name: 'Max' }], defaultEffort: 'max' },
        } : {}) }
      }
      async *stream(options) {
        const isMain = sdk.isAgentLoopRequest(options)
        physical.push({ role: isMain ? 'slow' : 'selector', requestHash: hash(JSON.parse(JSON.stringify({ provider: options.provider, model: options.model, messages: options.messages, tools: options.tools ?? [] }))),
          ...(!isMain ? { reasoningEffort: options.reasoningEffort ?? null, maxTokens: options.maxTokens ?? null, messages: options.messages } : {}) })
        if (physical.length > 20) throw new Error('fixture call budget exceeded')
        const blocks = []
        if (!isMain) blocks.push({ type: 'text', text: selectorReply })
        else {
          const index = mainCalls++
          if (mode === 'ptc' && !staged) {
            if (index === 0) blocks.push({ type: 'tool-call', id: 'scripted-program', name: 'run_code', arguments: JSON.stringify(directCall()) })
          } else if (enabled) {
            if (index === 0) {
              blocks.push({ type: scenario === 'reasoning-only' ? 'reasoning' : 'text', text: `<forge_edg>${scenario === 'malformed' ? '{bad' : JSON.stringify(graph)}</forge_edg>` })
              blocks.push({ type: 'tool-call', id: 'scripted-root', name: rows[0].action.name, arguments: JSON.stringify(rows[0].action.args) })
              if (scenario === 'batched') blocks.push({ type: 'tool-call', id: 'scripted-batch-edit', name: rows[1].action.name, arguments: JSON.stringify(rows[1].action.args) })
            }
          } else if (index < rows.length) {
            const row = rows[index]
            blocks.push({ type: 'tool-call', id: `scripted-${index}`, name: row.action.name, arguments: JSON.stringify(row.action.args) })
          }
          if (blocks.length === 0) blocks.push({ type: 'text', text: 'Fixture finished; inspect recorded outcomes.' })
        }
        for (const [index, block] of blocks.entries()) yield { type: 'block-end', index, block }
        if (isMain && mainCalls === 1 && scenario === 'steer-during-author') agent.steer(sdk.createUserMessage({ source: { kind: 'user-rpc', requestId: 'during-stream' }, content: [{ type: 'text', text: 'Report only; stop the continuation.' }] }))
        yield { type: 'usage', usage: { inputTokens: 100, outputTokens: 20 } } // Declared fixture values, never provider billing evidence.
        if (scenario === 'missing-finish' && isMain && mainCalls === 1) return
        yield { type: 'finish', reason: { kind: scenario === 'truncated' && isMain && mainCalls === 1 ? 'max-tokens' : blocks.some(b => b.type === 'tool-call') ? 'tool-calls' : 'stop' } }
      }
    }()
    host.llm.registerAdapter(['offline-script'], adapter)
    agent = await host.agentLoop.create(`fixture-${mode}-${enabled}-${scenario}`, { provider: 'offline-script', model: 'fixed-responses' }, { cwd: workspace })
    const task = sdk.createUserMessage({ source: { kind: 'user-rpc', requestId: 'fixture-start' }, content: [{ type: 'text', text: 'Fix sum and run the build and tests.' }] })
    if (scenario === 'branch') {
      const contexts = ['skill-catalog', 'time-context'].map(kind => sdk.createUserMessage({
        source: { kind, form: 'notice', summary: kind }, content: [{ type: 'text', text: `Fixture ${kind}: retain original task constraints.` }],
      }))
      for (const message of [task, ...contexts.slice(0, -1)]) agent.inject(message)
      agent.steer(contexts.at(-1))
    } else agent.followup(task)
    const runTimeout = setTimeout(() => agent.cancel({ kind: 'hook', reason: 'fixture timeout' }), 30000)
    try { await agent.activityDone } finally { clearTimeout(runTimeout) }
    assert.equal(agent.status, 'idle')
    assert.deepEqual(errors, [], 'real loop errors')
    if (mode === 'native') {
      for (const event of agent.session.snapshotEvents()) {
        if (event.type !== 'tool/result' || event.data.message.isError) continue
        const settled = results.find(result => result.callId === event.data.message.toolCallId)
        if (settled && ['ff_file', 'ff_edit'].includes(settled.name)) {
          assert.equal(event.data.meta?.forgeEvidence?.tool, settled.name, 'Forge evidence survives the real durable tool/result log')
        }
      }
    }
    let auditRows
    if (mountEntry) {
      const dir = path.join(root, 'data/harnessmm', hash(agent.session.id))
      const files = fs.readdirSync(dir)
      assert.equal(files.length, 1)
      auditRows = fs.readFileSync(path.join(dir, files[0]), 'utf8').trim().split('\n').map(JSON.parse)
      audit.push(...auditRows.map(row => row.event))
    }
    return { mode, enabled, scenario, staged, audit, physical, actions, results, checksStarted, harnessTransitions, linkedProfile,
      ...(auditRows ? { auditRows } : {}), promptPrefixPreserved: true,
      source: fs.readFileSync(path.join(workspace, 'sum.mjs'), 'utf8') }
  } finally {
    agent?.cancel({ kind: 'disposed' })
    disposeHarness?.()
    for (const fork of forks.reverse()) await fork.dispose()
    edit?.dispose()
    if (previousData === undefined) delete process.env.DSH_FORGE_DATA_DIR
    else process.env.DSH_FORGE_DATA_DIR = previousData
    assert.equal(path.dirname(path.resolve(root)), path.resolve(os.tmpdir()))
    assert.ok(path.basename(root).startsWith('forge-harnessmm-'))
    fs.rmSync(root, { recursive: true, force: true })
  }
}
