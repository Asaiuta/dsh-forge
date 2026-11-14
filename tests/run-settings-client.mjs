import assert from 'node:assert/strict'
import { build } from 'esbuild'
import vm from 'node:vm'

// Execute the real page and event handlers with deterministic hooks, HTTP and timers.
// This covers interaction/state; it makes no browser layout claim.
let active, passed = 0
const ok = label => console.log(`  ok ${++passed} - ${label}`)
const same = (a, b) => a && b && a.length === b.length && a.every((v, i) => Object.is(v, b[i]))
const React = {
  createElement(type, props, ...children) { return { type, props: { ...props, children: children.flat(Infinity).filter(v => v !== null && v !== false && v !== undefined) } } },
  Fragment: 'fragment',
  useState(initial) {
    const h = active, i = h.i++
    if (!(i in h.state)) h.state[i] = typeof initial === 'function' ? initial() : initial
    return [h.state[i], next => { h.state[i] = typeof next === 'function' ? next(h.state[i]) : next; h.dirty = true }]
  },
  useRef(initial) { const h = active, i = h.i++; return h.state[i] ??= { current: initial } },
  useEffect(fn, deps) {
    const h = active, i = h.i++
    if (!same(h.state[i]?.deps, deps)) h.effects.push(() => {
      h.state[i]?.cleanup?.()
      h.state[i] = { deps, cleanup: fn() }
    })
  },
  useMemo(fn, deps) {
    const h = active, i = h.i++
    if (!same(h.state[i]?.deps, deps)) h.state[i] = { deps, value: fn() }
    return h.state[i].value
  },
  useCallback(fn, deps) { return React.useMemo(() => fn, deps) },
}
const pending = [], timers = new Map()
let timerId = 0
const fetch = (url, options = {}) => new Promise((resolve, reject) => pending.push({
  url, options, reject,
  resolve: body => resolve({ ok: body.ok !== false, status: body.ok === false ? 500 : 200, text: async () => JSON.stringify(body) }),
}))
const output = await build({
  entryPoints: ['src/client/index.tsx'], bundle: true, write: false, format: 'cjs', jsx: 'transform',
  plugins: [{ name: 'settings-test', setup(b) {
    b.onResolve({ filter: /^react$/ }, () => ({ path: 'react', namespace: 'test' }))
    b.onResolve({ filter: /^@deepseek-ai\/dsh-client-ui-primitives$/ }, () => ({ path: 'primitives', namespace: 'test' }))
    b.onLoad({ filter: /.*/, namespace: 'test' }, args => ({ loader: 'js', contents: args.path === 'react'
      ? 'module.exports = globalThis.__React'
      : "module.exports = { Button:'button', Input:'input', SegmentedControl:'segmented', SegmentedTabs:'tabs', Tooltip:'tooltip', IconInfoOutlineRegular:'info-icon' }" }))
  } }],
})
const context = { module: { exports: {} }, __React: React, React, fetch, URL, console,
  setTimeout: fn => { timers.set(++timerId, fn); return timerId }, clearTimeout: id => timers.delete(id) }
context.exports = context.module.exports
vm.runInNewContext(output.outputFiles[0].text, context)
const { ForgeSettingsPage } = context.module.exports
function mount() {
  const h = { state: [], effects: [], dirty: true, props: { t: key => key } }
  h.render = () => { active = h; h.i = 0; h.dirty = false; h.tree = ForgeSettingsPage(h.props); h.effects.splice(0).forEach(fn => fn()) }
  h.unmount = () => h.state.forEach(s => s?.cleanup?.())
  h.render()
  return h
}
function nodes(tree) { return !tree || typeof tree !== 'object' ? [] : [tree, ...(tree.props?.children ?? []).flatMap(nodes)] }
function find(h, id) {
  const n = nodes(h.tree).find(n => n.props.id === id || (n.type === 'button' && n.props.children.includes(id)))
  assert.ok(n, id)
  return n.props
}
const text = h => nodes(h.tree).flatMap(n => n.props.children.filter(v => typeof v === 'string')).join(' ')
async function flush(h) { for (let i = 0; i < 4; i++) { await new Promise(r => setImmediate(r)); if (h.dirty) h.render() } }
function take(method = 'GET') {
  assert.equal(pending.length, 1, 'exactly one local HTTP request')
  const r = pending.shift()
  assert.equal(r.url, '/forge-config')
  assert.equal(r.options.method ?? 'GET', method)
  return r
}
function tick() { assert.equal(timers.size, 1); const [id, fn] = timers.entries().next().value; timers.delete(id); fn() }
const off = { surface: 'retrieval', hideBuiltinTools: false, harnessmmAvailable: true, harnessmmEnabled: false, harnessmmSelector: 'abstain', harnessmmActive: false }
const on = { ...off, harnessmmEnabled: true, harnessmmActive: true }
const respond = (r, state) => r.resolve({ ok: true, state })
async function start(state = off) { const h = mount(); respond(take(), state); await flush(h); return h }

const h = await start()
assert.equal(find(h, 'dfg-harnessmm').role, 'switch')
assert.equal(find(h, 'dfg-harnessmm').checked, false)
assert.equal(find(h, 'dfg-harnessmm').disabled, false)
assert.match(text(h), /harnessmmOff/)
ok('switch loads persisted state and actual runtime status')

find(h, 'dfg-surface').onChange('full'); await flush(h)
find(h, 'dfg-hide-tools').onChange({ target: { checked: true } }); await flush(h)
const toggle = find(h, 'dfg-harnessmm').onChange
toggle({ target: { checked: true } }); toggle({ target: { checked: true } })
await flush(h)
assert.equal(find(h, 'dfg-harnessmm').disabled, true)
assert.equal(find(h, 'save').disabled, true)
let r = take('POST')
assert.deepEqual(JSON.parse(r.options.body), { harnessmmEnabled: true })
respond(r, on); await flush(h)
assert.equal(find(h, 'dfg-harnessmm').checked, true)
assert.equal(find(h, 'dfg-surface').value, 'full')
assert.equal(find(h, 'dfg-hide-tools').checked, true)
assert.equal(find(h, 'save').disabled, false)
ok('rapid double toggle writes once and preserves both unsaved tool settings')

find(h, 'dfg-harnessmm').onChange({ target: { checked: false } }); await flush(h)
take('POST').resolve({ ok: false, error: 'reload failed' }); await flush(h)
assert.equal(find(h, 'dfg-harnessmm').checked, true)
assert.equal(find(h, 'dfg-surface').value, 'full')
assert.equal(find(h, 'dfg-hide-tools').checked, true)
assert.match(text(h), /reload failed/)
ok('failed write preserves the switch and drafts with a visible error')

find(h, 'save').onClick(); await flush(h)
r = take('POST')
assert.deepEqual(JSON.parse(r.options.body), { surface: 'full', hideBuiltinTools: true })
respond(r, { ...on, surface: 'full', hideBuiltinTools: true }); await flush(h)
assert.equal(find(h, 'save').disabled, true)
assert.equal(find(h, 'dfg-harnessmm').checked, true)
ok('ordinary Save does not include or reset HarnessMM')

find(h, 'dfg-harnessmm').onChange({ target: { checked: false } }); await flush(h)
r = take('POST'); assert.deepEqual(JSON.parse(r.options.body), { harnessmmEnabled: false })
respond(r, { ...off, surface: 'full', hideBuiltinTools: true }); await flush(h)
assert.match(text(h), /harnessmmOff/)
h.unmount()
const reloaded = await start({ ...off, surface: 'full', hideBuiltinTools: true })
assert.equal(find(reloaded, 'dfg-harnessmm').checked, false)
reloaded.unmount()
ok('disable takes effect and re-opening reads persisted state')

const absent = await start({ ...off, harnessmmAvailable: false })
assert.equal(find(absent, 'dfg-harnessmm').disabled, true)
assert.equal(find(absent, 'dfg-harnessmm-selector').disabled, true)
assert.match(text(absent), /harnessmmUnavailable/)
find(absent, 'dfg-harnessmm').onChange({ target: { checked: true } }); await flush(absent)
find(absent, 'dfg-harnessmm-selector').onChange({ target: { value: 'model' } }); await flush(absent)
assert.equal(pending.length, 0)
absent.unmount()
ok('old bundles cannot submit an unavailable toggle')

const waiting = await start({ ...on, harnessmmActive: false })
assert.match(text(waiting), /harnessmmPending/)
assert.doesNotMatch(text(waiting), /harnessmmOn/)
find(waiting, 'dfg-surface').onChange('full'); await flush(waiting)
tick(); respond(take(), on); await flush(waiting)
assert.match(text(waiting), /harnessmmOn/)
assert.equal(find(waiting, 'dfg-surface').value, 'full')
assert.equal(timers.size, 0)
waiting.unmount()
ok('pending activation polls locally and retains unsaved tool settings')

const timeout = await start({ ...on, harnessmmActive: false })
for (let i = 0; i < 10; i++) { tick(); respond(take(), { ...on, harnessmmActive: false }); await flush(timeout) }
assert.equal(timers.size, 0)
assert.match(text(timeout), /harnessmmPendingError/)
timeout.unmount()
const disposed = await start({ ...on, harnessmmActive: false })
tick(); r = take(); disposed.unmount(); respond(r, on); await flush(disposed)
assert.match(text(disposed), /harnessmmPending/)
assert.equal(timers.size, 0)
assert.equal(pending.length, 0)
ok('polling is bounded and late responses after unmount are ignored')

const policy = await start({ ...off, harnessmmSelector: 'model' })
assert.equal(find(policy, 'dfg-harnessmm-selector').value, 'model')
assert.equal(find(policy, 'dfg-harnessmm-selector').disabled, false, 'policy remains editable while disabled')
assert.equal(find(policy, 'dfg-harnessmm-status').className, 'dfg-sr-only')
assert.equal(find(policy, 'dfg-harnessmm-status').role, 'status')
const policyLabel = nodes(policy.tree).find(n => n.type === 'label' && n.props.htmlFor === 'dfg-harnessmm-selector')
assert.ok(policyLabel, 'selector has an associated visible label')
const hints = nodes(policy.tree).filter(n => n.type === 'tooltip')
assert.equal(hints.length, 2)
assert.ok(hints.every(n => n.props.openOnClick && n.props.portal))
assert.ok(nodes(policy.tree).filter(n => n.type === 'button' && n.props.className === 'dfg-info').every(n => n.props['aria-label']))
ok('persisted policy is editable while off; secondary copy lives in accessible info tooltips')

find(policy, 'dfg-surface').onChange('full'); await flush(policy)
find(policy, 'dfg-hide-tools').onChange({ target: { checked: true } }); await flush(policy)
const changePolicy = find(policy, 'dfg-harnessmm-selector').onChange
changePolicy({ target: { value: 'abstain' } })
changePolicy({ target: { value: 'model' } })
await flush(policy)
assert.equal(find(policy, 'dfg-harnessmm-selector').disabled, true)
assert.equal(find(policy, 'dfg-harnessmm').disabled, true)
r = take('POST')
assert.deepEqual(JSON.parse(r.options.body), { harnessmmSelector: 'abstain' })
respond(r, off); await flush(policy)
assert.equal(find(policy, 'dfg-harnessmm-selector').value, 'abstain')
assert.equal(find(policy, 'dfg-harnessmm').checked, false)
assert.equal(find(policy, 'dfg-surface').value, 'full')
assert.equal(find(policy, 'dfg-hide-tools').checked, true)
assert.equal(find(policy, 'save').disabled, false)
ok('policy change is single-flight and saves only its field, preserving the switch and tool drafts')

find(policy, 'dfg-harnessmm-selector').onChange({ target: { value: 'model' } }); await flush(policy)
take('POST').resolve({ ok: false, error: 'selector reload failed' }); await flush(policy)
assert.equal(find(policy, 'dfg-harnessmm-selector').value, 'abstain')
assert.match(text(policy), /selector reload failed/)
assert.equal(find(policy, 'dfg-surface').value, 'full')
find(policy, 'dfg-harnessmm-selector').onChange({ target: { value: 'model' } }); await flush(policy)
respond(take('POST'), { ...off, harnessmmSelector: 'model' }); await flush(policy)
assert.equal(find(policy, 'dfg-harnessmm-selector').value, 'model')
find(policy, 'discard').onClick(); await flush(policy)
assert.equal(find(policy, 'dfg-surface').value, 'retrieval')
assert.equal(find(policy, 'dfg-harnessmm-selector').value, 'model')
assert.equal(find(policy, 'save').disabled, true)
find(policy, 'dfg-harnessmm').onChange({ target: { checked: true } }); await flush(policy)
respond(take('POST'), { ...on, harnessmmSelector: 'model' }); await flush(policy)
assert.equal(find(policy, 'dfg-harnessmm-selector').value, 'model')
policy.unmount()
const persistedPolicy = await start({ ...on, harnessmmSelector: 'model' })
assert.equal(find(persistedPolicy, 'dfg-harnessmm-selector').value, 'model')
persistedPolicy.unmount()
ok('failed policy save can retry; discard, toggle and reopening preserve the persisted policy')

console.log(`\n${passed} settings behavior scenarios passed; no DOM/layout claims`)
