import assert from 'node:assert/strict'
import { createRequire } from 'node:module'
import test from 'node:test'
import { summarizeUsageEvents } from './session-usage-sanitize.mjs'

const require = createRequire(import.meta.url)
const { getEncoding } = require('js-tiktoken')
const encoding = getEncoding('o200k_base')

test('emits step usage and tool aggregates without arguments or result text', () => {
  const revision = 'a'.repeat(64)

  const events = [
    { seq: 1, type: 'assistant/message', data: { turn: 1, step: 4, usage: { inputTokens: 100, cacheReadTokens: 400, outputTokens: 10, totalTokens: 510 } } },
    { seq: 2, type: 'tool/call', data: { callId: 'private-call-a', name: 'forge_read', arguments: JSON.stringify({ path: 'private/path', revision }) } },
    { seq: 3, type: 'tool/result', data: { message: { toolCallId: 'private-call-a', content: [{ type: 'text', text: 'private result body' }] } } },
    { seq: 4, type: 'assistant/message', data: { turn: 1, step: 5, usage: { inputTokens: 50, outputTokens: 20, totalTokens: 70 } } },
    { seq: 5, type: 'tool/call', data: { callId: 'private-call-b', name: 'forge_edit', arguments: '{"path":"another/private/path"}' } },
    { seq: 6, type: 'assistant/message', data: { usage: { inputTokens: 999, outputTokens: 999 } } },
  ]

  const report = summarizeUsageEvents(events, 'o200k_base', 5)
  assert.equal(report.eventCount, 5)
  assert.deepEqual(report.lifecycleCounts, {
    stepStarts: 0,
    stepEnds: 0,
    assistantMessages: 2,
    assistantMessagesWithUsage: 2,
    toolCalls: 2,
    toolResults: 1,
  })
  assert.equal(report.stepCount, 2)
  assert.equal(report.steps[0].sourceEventIndex, 1)
  assert.equal(report.steps[0].contextInputTokens, 500)
  assert.equal(report.steps[0].outputTokens, 10)
  const readCallPayloadTokens = encoding.encode(JSON.stringify({ name: 'forge_read', arguments: { path: 'private/path', revision } })).length
  const editCallPayloadTokens = encoding.encode(JSON.stringify({ name: 'forge_edit', arguments: { path: 'another/private/path' } })).length
  assert.equal(report.steps[0].toolCallPayloadTokensEstimate, readCallPayloadTokens)
  assert.deepEqual(report.trackedArgumentFieldTokens.totals.revision, {
    occurrences: 1,
    tokens: encoding.encode(JSON.stringify({ revision })).length,
  })

  assert.equal(report.steps[0].toolResultTextTokensEstimate, encoding.encode('private result body').length)
  assert.deepEqual(report.topInputSteps[0], { index: 1, value: 500, toolNames: { forge_read: 1 } })
  assert.deepEqual(report.byTool.forge_read, {
    calls: 1,
    steps: 1,
    toolCallPayloadTokensEstimate: readCallPayloadTokens,
    resultTextTokensEstimate: encoding.encode('private result body').length,
  })
  assert.equal(report.totals.contextInputTokens, 550)
  assert.equal(report.totals.outputTokens, 30)
  assert.equal(report.totals.toolCallPayloadTokensEstimate,
    readCallPayloadTokens + editCallPayloadTokens)

  const serialized = JSON.stringify(report)
  for (const secret of ['private-call-a', 'private-call-b', 'private/path', 'another/private/path', 'private result body']) {
    assert.equal(serialized.includes(secret), false)
  }
})
