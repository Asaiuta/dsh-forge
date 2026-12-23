import assert from 'node:assert/strict'
import { build } from 'esbuild'
import { readFileSync } from 'node:fs'
import vm from 'node:vm'

// Execute the real page and event handlers with deterministic hooks and HTTP.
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
const pending = []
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
const context = { module: { exports: {} }, __React: React, React, fetch, URL, console }
context.exports = context.module.exports
vm.runInNewContext(output.outputFiles[0].text, context)
const { apply, ForgeSettingsPage } = context.module.exports
const { name } = JSON.parse(readFileSync(new URL('../package.json', import.meta.url), 'utf8'))
const slots = []
apply({
  locale: { bind: () => key => key, register() {} },
  effect: setup => setup(),
  slots: {
    inject: (_name, setup) => setup(),
    register: (options, page) => slots.push({ ...options, page }),
  },
  inject() {},
})
assert.deepEqual(slots.map(slot => slot.name), ['settings.section', 'plugins.row.config'])
assert.equal(slots[1].key, `${name}#${name}`)
assert.ok(slots.every(slot => slot.page === ForgeSettingsPage))
ok('settings navigation and the main plugin row open the same page')

function mount(view) {
  const h = { state: [], effects: [], dirty: true, props: { view, t: key => key } }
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
const initial = { hideBuiltinTools: false, statusCommand: true }
const changed = { hideBuiltinTools: true, statusCommand: false }
const respond = (r, state) => r.resolve({ ok: true, state })
async function start(state) {
  const h = mount()
  assert.match(text(h), /loading/)
  respond(take(), state)
  await flush(h)
  return h
}
function assertForm(h, state, dirty = false, busy = false) {
  assert.equal(find(h, 'dfg-hide-tools').checked, state.hideBuiltinTools)
  assert.equal(find(h, 'dfg-status-command').checked, state.statusCommand)
  for (const id of ['dfg-hide-tools', 'dfg-status-command']) assert.equal(find(h, id).disabled, busy)
  for (const id of ['save', 'discard']) assert.equal(find(h, id).disabled, busy || !dirty)
}
async function change(h, id, checked) {
  find(h, id).onChange({ target: { checked } })
  await flush(h)
  assert.equal(pending.length, 0, 'changes stay local until Save')
}

const summary = mount('summary')
assert.equal(text(summary), 'summary')
assert.equal(pending.length, 0)
summary.unmount()
ok('plugin summary makes no HTTP request')

const h = await start(initial)
const controls = nodes(h.tree).filter(n => ['input', 'select', 'button'].includes(n.type))
assert.deepEqual(controls.map(n => n.props.id ?? n.props.children[0]), ['dfg-hide-tools', 'dfg-status-command', 'save', 'discard'])
for (const input of controls.filter(n => n.type === 'input')) {
  assert.equal(input.props.type, 'checkbox')
  assert.ok(nodes(h.tree).some(n => n.type === 'label' && n.props.htmlFor === input.props.id))
}
assertForm(h, initial)
ok('the page loads both labeled switches and starts with a clean draft')

await change(h, 'dfg-status-command', false)
assertForm(h, { ...initial, statusCommand: false }, true)
find(h, 'discard').onClick()
await flush(h)
assertForm(h, initial)
assert.equal(pending.length, 0)
ok('discard restores the last saved values locally')

await change(h, 'dfg-hide-tools', true)
assertForm(h, { ...initial, hideBuiltinTools: true }, true)
await change(h, 'dfg-status-command', false)
find(h, 'save').onClick()
await flush(h)
assertForm(h, changed, true, true)
const failed = take('POST')
assert.deepEqual(JSON.parse(failed.options.body), changed)
failed.resolve({ ok: false, error: 'reload failed' })
await flush(h)
assertForm(h, changed, true)
assert.match(text(h), /reload failed/)
assert.ok(nodes(h.tree).some(n => n.props.role === 'alert'))
ok('a failed save keeps the draft and allows retry')

find(h, 'save').onClick()
await flush(h)
const retry = take('POST')
assert.equal(retry.options.headers['content-type'], 'application/json')
assert.deepEqual(JSON.parse(retry.options.body), changed)
respond(retry, changed)
await flush(h)
assertForm(h, changed)
assert.doesNotMatch(text(h), /reload failed/)
assert.match(text(h), /saved/)
assert.ok(nodes(h.tree).some(n => n.props.role === 'status'))
h.unmount()
const reopened = await start(changed)
assertForm(reopened, changed)
reopened.unmount()
assert.equal(pending.length, 0)
ok('Save persists just the two switches and reopening reads the saved values')

console.log(`\n${passed} settings behavior scenarios passed; no DOM/layout claims`)
