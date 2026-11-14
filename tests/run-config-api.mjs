import assert from 'node:assert/strict'
import { CONFIG_PATH, ConfigEditError, FORGE_ROW_ID, HARNESSMM_ROW_ID, nextConfig, readSettings, nextHarnessConfig, readHarnessSettings } from '../lib/config-api.js'

let passed = 0
const ok = (label) => console.log(`  ok ${++passed} - ${label}`)
const rejects = (run, pattern) => assert.throws(run, (error) => error instanceof ConfigEditError && pattern.test(error.message))

// Absent means the schema default, which is on.
assert.deepEqual(readSettings(undefined), { surface: 'retrieval', hideBuiltinTools: true })
assert.deepEqual(readSettings({ surface: 'unknown' }), { surface: 'retrieval', hideBuiltinTools: true })
assert.deepEqual(readSettings({ surface: 'full', hideBuiltinTools: false }), { surface: 'full', hideBuiltinTools: false })
assert.deepEqual(readSettings({ surface: 'full', hideBuiltinTools: true }), { surface: 'full', hideBuiltinTools: true })
ok('config reads retrieval by default and preserves full')

const foreign = { legacy: { endpoint: 'secret' } }
assert.deepEqual(nextConfig(foreign, { surface: 'full' }), { ...foreign, surface: 'full', hideBuiltinTools: true })
ok('unknown config keys survive a save')
assert.deepEqual(nextConfig({}, { surface: 'retrieval' }), { surface: 'retrieval', hideBuiltinTools: true })
assert.deepEqual(nextConfig({ hideBuiltinTools: true }, { surface: 'full' }), { surface: 'full', hideBuiltinTools: true })
assert.deepEqual(nextConfig({ hideBuiltinTools: true }, { surface: 'full', hideBuiltinTools: false }), { surface: 'full', hideBuiltinTools: false })
rejects(() => nextConfig({}, { surface: 'full', hideBuiltinTools: 'true' }), /hideBuiltinTools/)
rejects(() => nextConfig({}, { surface: 'replace' }), /surface/)
rejects(() => nextConfig({}, ['full']), /surface/)
ok('invalid surfaces are rejected')

assert.equal(FORGE_ROW_ID, 'dsh-forge')
assert.equal(CONFIG_PATH, '/forge-config')
ok('route path and row id are pinned')
assert.equal(HARNESSMM_ROW_ID, 'dsh-forge-harnessmm')
// Exact state expectations include the newly public selector field in the schema.
assert.deepEqual(readHarnessSettings(undefined, false, false), { harnessmmEnabled: false, harnessmmSelector: 'abstain', harnessmmAvailable: false, harnessmmActive: false })
assert.deepEqual(readHarnessSettings({ enabled: true }, true, false), { harnessmmEnabled: true, harnessmmSelector: 'abstain', harnessmmAvailable: true, harnessmmActive: false })
assert.deepEqual(readHarnessSettings({ enabled: true, selector: 'model' }, true, true), { harnessmmEnabled: true, harnessmmSelector: 'model', harnessmmAvailable: true, harnessmmActive: true })
assert.deepEqual(readHarnessSettings({ enabled: false, selector: 'abstain' }, true, true), { harnessmmEnabled: false, harnessmmSelector: 'abstain', harnessmmAvailable: true, harnessmmActive: true })
ok('availability, persisted intent, selector and actual activation are separate')
for (const selector of [undefined, null, '', 'MODEL', 'unknown', false, 1, [], {}]) {
  assert.equal(readHarnessSettings({ selector }, true, false).harnessmmSelector, 'abstain')
}
ok('missing or invalid persisted selectors normalize to abstain')
const harness = { enabled: false, selector: 'model', extra: { preserve: true } }
const before = structuredClone(harness)
const enabled = nextHarnessConfig(harness, { harnessmmEnabled: true })
assert.deepEqual(enabled, { ...before, enabled: true })
assert.deepEqual(harness, before, 'a pure toggle must not mutate its input')
assert.deepEqual(nextHarnessConfig(enabled, { harnessmmEnabled: false }), harness)
assert.deepEqual(enabled, { ...before, enabled: true }, 'a reverse toggle must not mutate its input')
assert.deepEqual(nextHarnessConfig(undefined, { harnessmmEnabled: true }), { enabled: true })
ok('toggle preserves selector and advanced options in both directions without mutation')
for (const enabled of [false, true]) {
  const current = { ...harness, enabled }
  const abstain = nextHarnessConfig(current, { harnessmmSelector: 'abstain' })
  assert.deepEqual(abstain, { ...before, enabled, selector: 'abstain' })
  assert.deepEqual(current, { ...before, enabled }, 'a pure selector edit must not mutate its input')
  assert.deepEqual(nextHarnessConfig(abstain, { harnessmmSelector: 'model' }), current)
  assert.deepEqual(abstain, { ...before, enabled, selector: 'abstain' }, 'a reverse selector edit must not mutate its input')
}
assert.deepEqual(nextHarnessConfig(undefined, { harnessmmSelector: 'model' }), { selector: 'model' })
ok('selector changes preserve enabled and advanced options without adding unrelated defaults')
for (const value of [undefined, null, 1, 'true', [], {}]) rejects(() => nextHarnessConfig({}, { harnessmmEnabled: value }), /布尔值/)
for (const value of [undefined, null, '', 'MODEL', 'unknown', true, 1, [], {}]) {
  rejects(() => nextHarnessConfig({}, { harnessmmSelector: value }), /harnessmmSelector|selector/)
}
ok('toggle and selector refuse values outside their own schemas')
for (const body of [undefined, null, true, 1, 'model', [], {}, { selector: 'model' }, { enabled: true }]) {
  rejects(() => nextHarnessConfig(harness, body), /./)
}
for (const body of [
  { harnessmmEnabled: true, surface: 'full' },
  { harnessmmEnabled: true, selector: 'model' },
  { harnessmmSelector: 'model', surface: 'full' },
  { harnessmmSelector: 'model', extra: 1 },
  { harnessmmEnabled: true, harnessmmSelector: 'model' },
  { harnessmmEnabled: false, harnessmmSelector: 'abstain' },
  { harnessmmEnabled: true, harnessmmSelector: undefined },
  { harnessmmSelector: 'model', harnessmmEnabled: undefined },
]) rejects(() => nextHarnessConfig(harness, body), /单独保存/)
assert.deepEqual(harness, before, 'refused writes must leave the input unchanged')
ok('only one public HarnessMM field is accepted per independent autosave')
console.log(`\n${passed} checks passed`)
