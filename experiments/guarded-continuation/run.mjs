import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { getEncoding } from 'js-tiktoken'
import { createHarness, digest, fixedSource } from './host.mjs'
import { compilePlan } from './plan.mjs'
import { fixturePlan, directFixture, directCall, expectedSourceHash } from './fixture.mjs'

const here = path.dirname(fileURLToPath(import.meta.url))
const modules = process.env.DSH_FORGE_DSH_MODULES
if (!modules) throw new Error('Set DSH_FORGE_DSH_MODULES to the isolated installed @deepseek-ai directory')
const output = path.resolve(process.argv[2] ?? path.join(here, 'out', `run-${new Date().toISOString().replace(/[:.]/g, '-')}`))
if (fs.existsSync(output) && fs.readdirSync(output).length > 0) throw new Error('Use a new or empty output directory; earlier evidence is never overwritten')
fs.mkdirSync(output, { recursive: true })
const encoding = getEncoding('o200k_base'), tokens = value => encoding.encode(typeof value === 'string' ? value : JSON.stringify(value)).length
assert.equal(digest(fixedSource), expectedSourceHash)
const mainScenarios = ['success', 'ambiguous', 'build-fails', 'test-fails', 'drift']
const contractScenarios = ['tool-denied', 'read-only', 'cancel', 'after-write-error']
const arms = ['native-sequential', 'ptc-direct', 'ptc-plan'], rows = []
const sourceFiles = ['PROTOCOL.md', 'plan.mjs', 'fixture.mjs', 'host.mjs', 'run.mjs', 'test.mjs', 'compile.mjs', 'extract-host.py',
  '../../src/host.ts', '../../src/tools-edit.ts', '../../src/tools-files.ts', '../../src/read-many.ts', '../../src/source-read.ts', '../../src/execution.ts']
const sources = Object.fromEntries(sourceFiles.map(name => [name, digest(fs.readFileSync(path.join(here, name)))]))
const manifestFile = path.resolve(modules, '../../manifest.json')
const hostManifest = JSON.parse(fs.readFileSync(manifestFile, 'utf8'))
const summary = { protocol: 'P0-2026-11-07', complete: false, node: process.version, platform: process.platform, sourceSha256: sources, host: { sourceSha256: hostManifest.sourceSha256, packages: hostManifest.packages },
  accounting: { tokenizer: 'o200k_base', measuredModelRequests: 0, scope: 'offline tool arguments and rendered complete results; excludes model reasoning, history replay, cache pricing and training' }, rows }
fs.writeFileSync(path.join(output, 'summary.json'), JSON.stringify(summary, null, 2))

try {
for (const scenario of [...mainScenarios, ...contractScenarios]) {
  const cohort = []
  for (const arm of arms) {
    const harness = await createHarness(modules, scenario)
    try {
      const definitions = harness.host.tools.definitions(harness.agent)
      const schemaTokens = arm === 'native-sequential'
        ? tokens(harness.native.describe(definitions).schemas)
        : tokens(harness.ptc.describe(definitions).schemas) + tokens(harness.ptc.renderSdk(definitions))
      let result, transportError = false
      const started = performance.now()
      if (arm === 'native-sequential') {
        const tools = Object.fromEntries(definitions.map(tool => [tool.name, args => harness.nativeCall(tool.name, args)]))
        result = await directFixture(tools, expectedSourceHash)
      } else {
        const call = arm === 'ptc-direct' ? directCall() : compilePlan(fixturePlan()).call
        const response = await harness.ptcCall(call)
        transportError = response.isError
        result = response.value?.result ?? { status: 'transport_error', content: response.content, error: response.error }
      }
      const elapsedMs = performance.now() - started
      const checks = harness.actions.filter(action => action.name === 'pilot_check').map(action => action.args.kind)
      const finalSha256 = harness.sourceHash()
      if (scenario === 'success') { assert.equal(result.status, 'completed'); assert.equal(finalSha256, expectedSourceHash); assert.deepEqual(checks, ['build', 'test']) }
      else {
        assert.notEqual(result.status, 'completed', scenario)
        assert.deepEqual(checks, scenario === 'test-fails' ? ['build', 'test'] : scenario === 'build-fails' ? ['build'] : [])
      }
      if (['cancel', 'after-write-error', 'tool-denied', 'test-fails', 'build-fails'].includes(scenario)) assert.equal(finalSha256, expectedSourceHash, 'a stopped chain must retain completed edits')
      if (['read-only', 'ambiguous'].includes(scenario)) assert.equal(finalSha256, harness.initialSourceHash, 'a refused edit must leave the original bytes intact')
      if (scenario === 'drift') assert.equal(finalSha256, digest(fixedSource + '// external change\n'), 'drift must be detected without undoing another writer')
      assert.ok(harness.actions.filter(action => action.name === 'ff_edit').length <= 1, 'no automatic edit retry')
      const childStarts = harness.events.filter(event => event.type === 'tool/ptc-dispatch-start')
      const childEnds = harness.events.filter(event => event.type === 'tool/ptc-dispatch')
      if (arm !== 'native-sequential') {
        assert.equal(childStarts.length, childEnds.length, 'every started child has a settled event')
        assert.equal(new Set(childStarts.map(event => event.value.subCallId)).size, childStarts.length, 'child IDs are unique')
        for (const start of childStarts) assert.ok(childEnds.some(end => end.value.subCallId === start.value.subCallId), 'settled child id must match')
      }
      const row = { scenario, arm, status: result.status, at: result.at ?? null, reason: result.reason ?? null, transportError,
        finalSha256, checks, topLevelToolCalls: harness.topCalls.length, capabilityDispatches: harness.actions.length,
        ptcChildStarts: childStarts.length, ptcChildEnds: childEnds.length, elapsedMs: Math.round(elapsedMs),
        inputArgumentsTokens: harness.topCalls.reduce((n, call) => n + tokens(call.args), 0),
        renderedResultTokens: harness.topCalls.reduce((n, call) => n + tokens(call.result.content.map(part => part.text ?? '').join('\n')), 0),
        canonicalResultTokens: harness.topCalls.reduce((n, call) => n + tokens(call.result.value ?? call.result.error ?? null), 0),
        catalogTokensPerPresentation: schemaTokens,
      }
      rows.push(row); cohort.push({ row, actions: harness.actions })
      fs.writeFileSync(path.join(output, `${scenario}.${arm}.json`), JSON.stringify({ row, result, actions: harness.actions, topCalls: harness.topCalls, events: harness.events }, null, 2))
      console.log(`PASS ${scenario} ${arm}: ${row.status}, ${row.topLevelToolCalls} outer / ${row.capabilityDispatches} capability calls`)
      fs.writeFileSync(path.join(output, 'summary.json'), JSON.stringify(summary, null, 2))
    } finally { await harness.dispose() }
  }
  for (const entry of cohort.slice(1)) {
    assert.equal(entry.row.finalSha256, cohort[0].row.finalSha256, `${scenario}: final bytes differ across arms`)
    assert.deepEqual(entry.actions, cohort[0].actions, `${scenario}: literal action sequence differs across arms`)
    if (mainScenarios.includes(scenario)) {
      assert.equal(entry.row.status, cohort[0].row.status)
      assert.equal(entry.row.at, cohort[0].row.at)
      assert.equal(entry.row.reason, cohort[0].row.reason)
    }
  }
}
summary.complete = true
summary.executions = rows.length
summary.mainExecutions = mainScenarios.length * arms.length
summary.contractExecutions = contractScenarios.length * arms.length
fs.writeFileSync(path.join(output, 'summary.json'), JSON.stringify(summary, null, 2))
fs.writeFileSync(path.join(output, 'example-plan.json'), JSON.stringify(fixturePlan(), null, 2))
fs.writeFileSync(path.join(output, 'example-run-code.json'), JSON.stringify(compilePlan(fixturePlan()).call, null, 2))
console.log(`Complete: ${rows.length}/${rows.length} local executions; physical model requests: 0`)
console.log(`Evidence: ${output}`)
} catch (error) {
  summary.failure = String(error?.stack ?? error)
  fs.writeFileSync(path.join(output, 'summary.json'), JSON.stringify(summary, null, 2))
  throw error
}
