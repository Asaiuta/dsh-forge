import assert from 'node:assert/strict'
import { test } from 'node:test'
import path from 'node:path'
import { createRequire } from 'node:module'
import { pathToFileURL } from 'node:url'
import { Context } from '@deepseek-ai/cordis'
import { ToolRuntime, defineTool } from '@deepseek-ai/dsh-tools'
import { installBuiltinWrites } from '../src-ng/builtin-writes.ts'
import { resolveConfig } from '../src-ng/config.ts'

function fixture(raw = {}, bash = true, forgeFile = true) {
  const names = ['read', 'glob', 'grep', 'edit', 'write', 'apply_patch', 'forge_query', 'forge_edit', ...(forgeFile ? ['forge_file'] : []),
    'ops_inspect_local_file', 'ops_read_files', 'ops_stat', 'ops_glob', 'ops_grep', 'ops_copy', 'ops_edit_file', 'ops_result',
    'pwsh', ...(bash ? ['forge_bash'] : [])]
  const definitions = new Map(names.map(name => [name, { name }]))
  const owned = new Map([...definitions].filter(([name]) => name.startsWith('forge_')))
  const denied = new Set(), suppressed = new Set(), listeners = new Map()
  const fs = { resolve() {}, processPath() {}, processPathFromHostPath: file => path.resolve(file), stat() {} }
  // 0.3 scoped registry: visible(scope), names(scope), registered(name, scope), restrict(filter).
  // A suppressed name models a tool whose per-agent registration is not yet admitted.
  const visibleMap = () => new Map([...definitions].filter(([name]) => !denied.has(name) && !suppressed.has(name)))
  const tools = {
    visible: () => visibleMap(),
    names: () => ({ restrictable: new Set(definitions.keys()), known: new Set(definitions.keys()) }),
    registered: name => visibleMap().get(name),
    restrict: ({ deny }) => { deny.forEach(name => denied.add(name)); return () => deny.forEach(name => denied.delete(name)) },
  }
  const agent = { session: { id: 'route-session', header: { cwd: process.cwd() } }, ctx: { get: name => ({ fs, tools })[name] } }
  const host = { tools, get: name => name === 'agents' ? { list: () => [agent] } : undefined,
    on: (event, listener) => { listeners.set(event, listener); return () => listeners.delete(event) } }
  const routing = installBuiltinWrites(host, resolveConfig(raw), owned)
  const dispatch = (event, args) => listeners.get('internal/dispatch')?.('emit', event, args)
  return { definitions, owned, denied, suppressed, agent, routing, dispatch, tools, listeners, fs }
}

// The agent loop hands `llm/stream` a deep-frozen request (Object.freeze over
// header.tools). An in-place rewrite throws inside the waterfall and fails the
// whole turn, and `next()` takes no replacement options — so this plugin must
// not register a request-boundary interceptor at all. Request schemas belong to
// the host; only registry-level masking is legitimate here.
test('no llm/stream interception: the frozen host request stays untouched', () => {
  const f = fixture({ hideBuiltinTools: false, preferForgeTools: true })
  assert.equal(f.listeners.has('llm/stream'), false, 'loop requests are deep-frozen and cannot be rewritten')
  f.routing.dispose()
  assert.equal(f.listeners.size, 0)
})

test('transport failure restores fallbacks and recovery reapplies reversible masks', () => {
  const f = fixture()
  assert.equal(f.denied.has('read'), true)
  f.dispatch('tools/result', [{ name: 'forge_query', agent: f.agent }, { isError: true, error: { message: 'EPARAM: invalid range' } }])
  assert.equal(f.denied.has('read'), true)
  f.dispatch('tools/result', [{ name: 'forge_query', agent: f.agent }, { isError: true, error: { message: 'forge-core exited (1); inspect in-flight mutations' } }])
  assert.deepEqual([...f.denied], ['pwsh'], 'sidecar failure does not disable Bash')
  f.dispatch('tools/result', [{ name: 'forge_bash', agent: f.agent }, { isError: false }])
  assert.deepEqual([...f.denied], ['pwsh'], 'Bash success does not establish sidecar recovery')
  f.dispatch('tools/result', [{ name: 'forge_query', agent: f.agent }, { isError: false }])
  assert.equal(f.denied.has('ops_inspect_local_file'), false, 'OPS authority remains unchanged after recovery')
  assert.equal(f.denied.has('write'), true)
  f.routing.dispose()
  assert.equal(f.denied.size, 0)
})

test('OPS read overlap follows native scope, PTC changes, provider readiness and explicit opt-out', () => {
  for (const preferForgeTools of [true, false]) {
    const f = fixture({ hideBuiltinTools:false, preferForgeTools })
    const reads = ['ops_inspect_local_file','ops_read_files']
    const check = hidden => {
      f.dispatch('tools/change', [])
      for (const name of reads) assert.equal(f.denied.has(name), hidden)
      for (const name of ['ops_stat','ops_glob','ops_grep','ops_copy','ops_edit_file','ops_result','read']) assert.ok(!f.denied.has(name))
    }
    check(false)
    const native = () => [...f.tools.visible().values()]
    f.tools.getAll = native
    check(preferForgeTools)
    f.tools.getAll = () => [{name:'run_code'}]
    check(false)
    f.tools.getAll = native
    check(preferForgeTools)
    f.suppressed.add('forge_query')
    check(false)
    f.suppressed.clear()
    check(preferForgeTools)
    f.fs.processPathFromHostPath = () => undefined
    check(false)
    f.routing.dispose()
  }
})

test('Bash hides pwsh even with both optional tool-routing flags disabled', () => {
  const f = fixture({ hideBuiltinTools: false, preferForgeTools: false })
  assert.deepEqual([...f.denied], ['pwsh'])
  assert.equal(f.tools.visible().has('forge_bash'), true)
  f.routing.dispose()
  assert.equal(f.tools.visible().has('pwsh'), true)
  assert.equal(f.listeners.size, 0)
})

test('pwsh remains available when Bash is not registered', () => {
  for (const raw of [{}, { hideBuiltinTools: false, preferForgeTools: false }]) {
    const f = fixture(raw, false)
    assert.equal(f.tools.visible().has('pwsh'), true)
    assert.equal(f.tools.visible().has('forge_bash'), false)
    f.routing.dispose()
  }
})

test('core profile without forge_file leaves native write available', () => {
  const f = fixture({}, true, false)
  assert.equal(f.tools.visible().has('write'), true)
  assert.equal(f.denied.has('write'), false)
  assert.equal(f.tools.visible().has('apply_patch'), true)
  f.routing.dispose()
})

test('native patches require both replacements and keep the host grant path in confined sessions', () => {
  const f = fixture()
  assert.equal(f.denied.has('apply_patch'), true)
  for (const name of ['forge_edit', 'forge_file']) {
    f.suppressed.add(name)
    f.dispatch('tools/change', [])
    assert.ok(f.tools.visible().has('apply_patch'))
    f.suppressed.delete(name)
    f.dispatch('tools/change', [])
    assert.equal(f.denied.has('apply_patch'), true)
  }
  f.fs.sandboxMode = 'workspace-write'
  f.fs.checkedTarget = f.fs.withLock = () => {}
  const previous = f.agent.ctx.get
  f.agent.ctx.get = key => key === 'sandboxPolicy' ? {resolve: () => ({mode:'workspace-write'})} : previous(key)
  f.dispatch('tools/change', [])
  for (const name of ['edit','write','apply_patch']) assert.ok(f.tools.visible().has(name))
  assert.ok(f.denied.has('read'))
  f.routing.dispose()
})

test('discovering file operations masks native write only while the Forge file pack is admitted', () => {
  const f = fixture()
  f.suppressed.add('forge_file')
  f.denied.delete('write')
  f.dispatch('tools/change', [])
  assert.equal(f.tools.visible().has('write'), true)
  assert.equal(f.tools.visible().has('forge_file'), false)
  assert.match(f.routing.status(f.agent), /forge_file unavailable or conditional/)

  f.suppressed.delete('forge_file')
  f.definitions.set('forge_discover', { name: 'forge_discover' })
  f.owned.set('forge_discover', f.definitions.get('forge_discover'))
  f.dispatch('tools/result', [{ agent: f.agent, name: 'forge_discover' }, { isError: false }])
  assert.equal(f.tools.visible().has('forge_file'), true)
  assert.equal(f.tools.visible().has('write'), false)

  f.suppressed.add('forge_file')
  f.dispatch('tools/change', [])
  assert.equal(f.tools.visible().has('forge_file'), false)
  assert.equal(f.tools.visible().has('write'), true)
  f.routing.dispose()
})

test('Bash removal, shadows and conditional visibility restore pwsh before the next step', () => {
  const f = fixture()
  const bash = f.definitions.get('forge_bash')
  const reconcile = () => f.dispatch('tools/change', [])
  f.definitions.delete('forge_bash')
  reconcile()
  assert.equal(f.tools.visible().has('pwsh'), true)
  f.definitions.set('forge_bash', { name: 'forge_bash' })
  reconcile()
  assert.equal(f.tools.visible().has('pwsh'), true, 'another plugin does not own this replacement')
  f.definitions.set('forge_bash', bash)
  f.suppressed.add('forge_bash')
  reconcile()
  assert.equal(f.tools.visible().has('pwsh'), true)
  f.suppressed.delete('forge_bash')
  reconcile()
  assert.equal(f.tools.visible().has('pwsh'), false)
  f.dispatch('agent/disposed', [{ agent: f.agent }])
  assert.equal(f.tools.visible().has('pwsh'), true)
  f.dispatch('agent/created', [{ agent: f.agent }])
  assert.equal(f.tools.visible().has('pwsh'), false)
  f.routing.dispose()
  assert.equal(f.tools.visible().has('pwsh'), true)
})

test('Bash shell selection is independent of file mutation fences', () => {
  const f = fixture()
  f.fs.sandboxMode = 'workspace-write'
  f.dispatch('agent/inbox/claimed', [{ agent: f.agent }])
  assert.equal(f.tools.visible().has('write'), true)
  assert.equal(f.tools.visible().has('pwsh'), false)
  assert.equal(f.tools.visible().has('forge_bash'), true)
  f.routing.dispose()
})

test('SDK scopes expose one shell and restore pwsh when Bash is unregistered', async (t) => {
  const require = createRequire(import.meta.url)
  const sdkRequire = createRequire(require.resolve('@deepseek-ai/dsh-tools'))
  const { createScope } = await import(pathToFileURL(sdkRequire.resolve('@deepseek-ai/dsh-scope')).href)
  const ctx = new Context()
  ctx.provide('systemPrompt', { tools() { return () => {} }, section() { return () => {} } })
  const runtime = ctx.plugin(ToolRuntime)
  t.after(() => runtime.dispose())
  await new Promise(resolve => setImmediate(resolve))
  const tools = ctx.get('tools')
  const agents = ['bash-agent', 'pwsh-agent'].map(id => {
    const agent = { session: { header: { id, cwd: process.cwd() } } }
    const scope = createScope(ctx, agent)
    agent.ctx = scope.ctx
    t.after(() => scope.dispose())
    return agent
  })
  const definition = name => defineTool({
    name, description: name, parameters: {},
    output: { schema: { type: 'object', additionalProperties: false, properties: {} }, render: () => [] },
    execute: () => ({}),
  })
  const bash = definition('forge_bash')
  const disposers = [tools.register(definition('pwsh')), tools.register(bash)]
  const blockBash = agents[1].ctx.get('tools').restrict({ deny: ['forge_bash'] })
  const host = {
    tools, on: ctx.on.bind(ctx),
    get: name => name === 'agents' ? { list: () => agents } : ctx.get(name),
  }
  const routing = installBuiltinWrites(host, resolveConfig({ hideBuiltinTools: false, preferForgeTools: false }),
    new Map([['forge_bash', bash]]))
  t.after(() => { routing.dispose(); blockBash(); for (const dispose of disposers.reverse()) dispose() })
  const visible = agent => [...tools.view(agent).visible.keys()]
  assert.deepEqual(visible(agents[0]), ['forge_bash'], routing.status(agents[0]))
  assert.deepEqual(tools.schemas(agents[0]).map(tool => tool.name), ['forge_bash'])
  assert.equal(tools.resolveExecution('pwsh', agents[0], true), undefined, 'nested calls also respect shell replacement')
  assert.deepEqual(visible(agents[1]), ['pwsh'])
  disposers.pop()()
  assert.deepEqual(visible(agents[0]), ['pwsh'], 'tools/change restores the fallback synchronously')
  disposers.push(tools.register(bash))
  assert.deepEqual(visible(agents[0]), ['forge_bash'])
  assert.deepEqual(visible(agents[1]), ['pwsh'], 'another scope retains its own shell selection')
  routing.dispose()
  assert.equal(tools.view(agents[0]).visible.has('pwsh'), true)
})
