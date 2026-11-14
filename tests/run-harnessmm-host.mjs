import assert from 'node:assert/strict'
import test from 'node:test'
import fs from 'node:fs'
import path from 'node:path'
import { runHost } from './lib/harnessmm-host.mjs'
import { verifyCertificates, verifyAudit } from '../src/harnessmm.ts'

const modules = process.env.DSH_FORGE_HARNESSMM_MODULES
if (!modules || !fs.existsSync(path.join(modules, 'dsh-agent-loop/lib/index.js'))) throw new Error('Set DSH_FORGE_HARNESSMM_MODULES to the extracted installed @deepseek-ai directory; host tests never silently skip')
const records = []
async function run(options) {
  const value = await runHost({ modules, ...options })
  const certificates = verifyCertificates(value.audit, options.enabled ? value.physical : undefined)
  assert.equal(value.audit.filter(e => e.type === 'slow-start').length, options.enabled ? value.physical.filter(r => r.role === 'slow').length : 0)
  assert.equal(certificates, value.audit.filter(e => e.type === 'certificate').length)
  records.push({ ...value, certificates })
  return { ...value, certificates }
}
test('real AgentLoop four arms: native reuse; already grouped PTC has no extra bypass', async () => {
  const arms = []
  for (const mode of ['native', 'ptc']) for (const enabled of [false, true]) {
    const r = await run({ mode, enabled }); arms.push(r)
    assert.equal(r.source, 'export function sum(a,b) { return a+b }\n')
    assert.equal(r.results.at(-1).result.isError, false, JSON.stringify({ mode, enabled, result: r.results.at(-1) }))
  }
  assert.deepEqual(arms.map(r => r.physical.length), [5, 2, 2, 2])
  assert.deepEqual(arms.map(r => r.certificates), [0, 3, 0, 0])
  assert.deepEqual(arms[0].actions, arms[1].actions)
  assert.deepEqual(arms[2].actions, arms[3].actions)
})
test('staged PTC retains graph across outer programs; child calls do not count', async () => {
  const r = await run({ mode: 'ptc', enabled: true, staged: true })
  assert.equal(r.certificates, 3)
  assert.equal(r.physical.length, 2)
  assert.equal(r.results.length, 4)
  assert.ok(r.audit.filter(e => e.type === 'certificate').every(e => e.action.name === 'run_code' && e.scope === 'outer-tool-call'))
})

test('a compact checkpoint at the real request seam discards the old graph before another tool dispatch', async () => {
  const r = await run({ mode: 'native', enabled: true, scenario: 'compaction', selector: 'model', admissionThresholdTokens: 0 })
  assert.match(r.source, /return a\+b/)
  assert.deepEqual(r.checksStarted, [])
  assert.equal(r.certificates, 1)
  assert.ok(r.audit.some(e => e.type === 'invalidate' && e.reason === 'compaction-boundary'))
  assert.equal(r.physical.filter(p => p.role === 'selector').length, 0)
  assert.equal(r.physical.filter(p => p.role === 'slow').length, 2)
})
for (const mode of ['native', 'ptc']) for (const scenario of ['build-fails', 'test-fails', 'denied', 'read-only', 'drift', 'cancel', 'after-write-error', 'steer']) {
  test(`${mode}: ${scenario} stops reuse and preserves completed effects`, async () => {
    const r = await run({ mode, enabled: true, staged: true, scenario })
    if (['build-fails', 'denied'].includes(scenario)) assert.ok(!r.actions.some(a => a.name === 'pilot_check' && a.args.kind === 'test'))
    if (['drift', 'cancel', 'after-write-error', 'steer', 'read-only'].includes(scenario)) assert.ok(!r.actions.some(a => a.name === 'pilot_check'))
    if (scenario === 'read-only') assert.match(r.source, /return a-b/)
    else assert.match(r.source, /return a\+b/)
    assert.ok(r.audit.some(e => e.type === 'invalidate'))
  })
}
test('multiple ready nodes use the actual local selector adapter and charge its call', async () => {
  const r = await run({ mode: 'native', enabled: true, scenario: 'branch', selector: 'model', admissionThresholdTokens: 0 })
  assert.equal(r.physical.filter(p => p.role === 'selector').length, 1)
  assert.equal(r.audit.filter(e => e.type === 'usage' && e.role === 'selector').length, 1)
  assert.equal(r.certificates, 3)
  const selection = r.physical.find(p => p.role === 'selector')
  assert.equal(selection.reasoningEffort, 'off')
  assert.equal(selection.maxTokens, 32)
  const payload = JSON.parse(r.audit.find(e => e.type === 'selector-start').payload)
  assert.deepEqual(payload.instructions.filter(m => m.role === 'user').map(m => m.text), [
    'Fix sum and run the build and tests.',
    ...['skill-catalog', 'time-context'].map(kind => `Fixture ${kind}: retain original task constraints.`),
    'Current runtime context. This snapshot supersedes earlier runtime-context snapshots.\n\nFixture runtime-context: retain original task constraints.',
  ])
  assert.equal(Object.keys(payload.receipts).length, 1)
  assert.equal(payload.candidates.length, 2)
})

test('an adapter without explicit off support defers selection before model dispatch', async () => {
  const r = await run({ mode: 'native', enabled: true, scenario: 'branch', selector: 'model', selectorSupportsOff: false, admissionThresholdTokens: 0 })
  assert.equal(r.certificates, 1)
  assert.equal(r.physical.filter(p => p.role === 'selector').length, 0)
  assert.equal(r.audit.find(e => e.type === 'selector-end').finish, 'error')
  assert.deepEqual(r.checksStarted, [])
})
test('selector abstention or malformed action proposal returns to the slow actor', async () => {
  for (const selectorReply of ['{"id":null}', '{"id":"build","args":{"kind":"test"}}']) {
    const r = await run({ mode: 'native', enabled: true, scenario: 'branch', selector: 'model', selectorReply, admissionThresholdTokens: 0 })
    assert.equal(r.certificates, 1)
    assert.equal(r.actions.some(a => a.name === 'pilot_check'), false)
    assert.equal(r.physical.filter(p => p.role === 'slow').length, 2)
  }
})
test('admission threshold defers multi-candidate substitution whose saving cannot cover the selector cap', async () => {
  // Fixture slow usage is 120 tokens; selector cap 32; default threshold 1024 → 120−32 ≤ 1024 → no substitution.
  const r = await run({ mode: 'native', enabled: true, scenario: 'branch', selector: 'model' })
  assert.equal(r.physical.filter(p => p.role === 'selector').length, 0)
  assert.equal(r.audit.filter(e => e.type === 'admission-deferred').length, 1, JSON.stringify(r.audit.filter(e => e.type.startsWith('admission'))))
  assert.equal(r.audit.find(e => e.type === 'admission-deferred').slowTokens, 120)
  assert.equal(r.certificates, 1)
  assert.equal(r.physical.filter(p => p.role === 'slow').length, 2)
})
test('synthetic thinking block precedes every substituted tool call', async () => {
  const r = await run({ mode: 'native', enabled: true })
  assert.equal(r.certificates, 3)
  assert.equal(r.audit.filter(e => e.type === 'synthetic-thinking').length, 3)
  assert.equal(r.physical.length, 2)
})
for (const mode of ['native', 'ptc']) test(`${mode}: dispatch rechecks snapshots after policy/approval`, async () => {
  const r = await run({ mode, enabled: true, staged: true, scenario: 'late-drift' })
  assert.deepEqual(r.checksStarted, [])
  assert.equal(r.audit.some(e => e.type === 'watch' && e.phase === 'dispatch' && !e.matched), true)
  assert.equal(r.physical.length, 2)
})
test('unmarked auxiliary calls with the same session ID cannot consume the graph', async () => {
  const r = await run({ mode: 'native', enabled: true, scenario: 'side-call' })
  assert.equal(r.certificates, 3)
  assert.equal(r.physical.length, 3)
  assert.equal(r.audit.some(e => e.type === 'selector-start'), false)
})
for (const scenario of ['malformed', 'truncated', 'missing-finish', 'steer-during-author', 'reasoning-only']) test(`${scenario}: no continuation is admitted`, async () => {
  const r = await run({ mode: 'native', enabled: true, scenario })
  assert.equal(r.certificates, 0)
  assert.equal(r.audit.some(e => e.type === 'author'), false)
  assert.equal(r.actions.some(a => a.name === 'ff_edit'), false)
  if (scenario === 'reasoning-only') assert.ok(r.audit.some(e => e.type === 'author-skipped' && e.reason === 'no-text-envelope' && e.outerCalls === 1))
})
test('settings toggle mounts, disables and re-enables the built plugin through Cordis with verifiable audit', async () => {
  const r = await run({ mode: 'native', enabled: true, mountEntry: true })
  const verified = verifyAudit(r.auditRows)
  assert.equal(verified.closed, true)
  assert.equal(verified.certificates, 3)
  assert.deepEqual(r.harnessTransitions, [false, true, false, true].map(enabled => ({ enabled, active: enabled, authorSections: enabled ? 1 : 0 })))
})
test('ordinary native same-message batching survives an ineligible graph envelope', async () => {
  const r = await run({ mode: 'native', enabled: true, scenario: 'batched' })
  assert.equal(r.certificates, 0)
  assert.deepEqual(r.actions.map(a => a.name), ['ff_read', 'ff_edit'])
  assert.match(r.source, /return a\+b/)
  assert.equal(r.physical.length, 2)
})

test.after(() => {
  if (!process.env.DSH_FORGE_HARNESSMM_REPORT) return
  const file = path.resolve(process.env.DSH_FORGE_HARNESSMM_REPORT)
  fs.mkdirSync(path.dirname(file), { recursive: true })
  fs.writeFileSync(file, JSON.stringify({ upstreamRequests: 0, model: 'offline-script/fixed-responses', costEvidence: false, records }, null, 2), { flag: 'wx' })
})
