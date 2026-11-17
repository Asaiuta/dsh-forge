import assert from 'node:assert/strict'
import { test } from 'node:test'
import path from 'node:path'
import { installBuiltinWrites } from '../src-ng/builtin-writes.ts'
import { resolveConfig } from '../src-ng/config.ts'

function fixture(raw = {}) {
  const names = ['read', 'glob', 'grep', 'edit', 'write', 'forge_read', 'forge_search', 'forge_edit', 'forge_file',
    'ops_inspect_local_file', 'ops_read_files', 'ops_stat', 'ops_glob', 'ops_grep', 'ops_copy', 'ops_edit_file', 'ops_result']
  const definitions = new Map(names.map(name => [name, { name }]))
  const owned = new Map([...definitions].filter(([name]) => name.startsWith('forge_')))
  const denied = new Set(), listeners = new Map()
  const fs = { resolve() {}, processPath() {}, processPathFromHostPath: file => path.resolve(file), stat() {} }
  const tools = {
    view: () => ({ visible: new Map([...definitions].filter(([name]) => !denied.has(name))),
      restrictableNames: new Set(definitions.keys()), registrations: new Map([...definitions.keys()].map(name => [name, {}])) }),
    restrict: ({ deny }) => { deny.forEach(name => denied.add(name)); return () => deny.forEach(name => denied.delete(name)) },
  }
  const agent = { session: { id: 'route-session', header: { cwd: process.cwd() } }, ctx: { get: name => ({ fs, tools })[name] } }
  const host = { tools, get: name => name === 'agents' ? { list: () => [agent] } : undefined,
    on: (event, listener) => { listeners.set(event, listener); return () => listeners.delete(event) } }
  const routing = installBuiltinWrites(host, resolveConfig(raw), owned)
  const dispatch = (event, args) => listeners.get('internal/dispatch')?.('emit', event, args)
  return { definitions, owned, denied, agent, routing, dispatch, tools, listeners }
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
  f.dispatch('tools/result', [{ name: 'forge_read', agent: f.agent }, { isError: true, error: { message: 'EPARAM: invalid range' } }])
  assert.equal(f.denied.has('read'), true)
  f.dispatch('tools/result', [{ name: 'forge_read', agent: f.agent }, { isError: true, error: { message: 'forge-core exited (1); inspect in-flight mutations' } }])
  assert.equal(f.denied.size, 0)
  f.dispatch('tools/result', [{ name: 'forge_read', agent: f.agent }, { isError: false }])
  assert.equal(f.denied.has('ops_inspect_local_file'), false, 'OPS authority remains unchanged after recovery')
  assert.equal(f.denied.has('write'), true)
  f.routing.dispose()
  assert.equal(f.denied.size, 0)
})
