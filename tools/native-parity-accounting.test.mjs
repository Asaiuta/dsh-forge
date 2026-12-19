import assert from 'node:assert/strict'
import { createRequire } from 'node:module'
import test from 'node:test'
import { createMeter } from './native-parity-accounting.mjs'

const require = createRequire(import.meta.url)
const { getEncoding } = require('js-tiktoken')
const encoding = getEncoding('cl100k_base')
const count = text => encoding.encode(text).length

test('accounts projected schemas, explicit tool turns and carried synthetic history', () => {
  const definitions = [
    { name: 'search', parameters: { type: 'object', properties: { q: { type: 'string' } } } },
    { name: 'read', parameters: { type: 'object' } },
  ]
  let projected = 0
  const project = definition => {
    projected++
    return { name: definition.name, parameters: definition.parameters }
  }
  const guidance = 'Use search before reading.'
  const meter = createMeter({ encoding, definitions, guidance, project, reuseDiscount: 0.5 })
  const firstArgs = ' { "q":"token" } '
  const firstText = 'Found one result.'
  const secondArgs = { path: 'README.md' }
  const secondText = 'Rendered file contents.'

  const first = meter.turn([{ name: 'search', args: firstArgs, text: firstText }])
  const second = meter.turn([{ name: 'read', args: secondArgs, text: secondText }])
  const result = meter.finish()

  const schemas = definitions.map(definition => ({ name: definition.name, parameters: definition.parameters }))
  const schemaArray = JSON.stringify(schemas)
  const injected = count(schemaArray) + count(guidance)
  const firstHistory = `[{"call":{"name":"search","args":${firstArgs}},"result":${JSON.stringify(firstText)}}]`

  assert.equal(projected, 2)
  assert.deepEqual(result.schemas, schemas)
  assert.equal(result.schemaTokens.perDefinition[0].tokens, count(JSON.stringify(schemas[0])))
  assert.equal(result.schemaTokens.array, count(schemaArray))
  assert.equal(result.guidanceTokens, count(guidance))
  assert.equal(first.injectedTokens.total, injected)
  assert.equal(first.historyTokens, 0)
  assert.equal(second.historyTokens, count(firstHistory))
  assert.equal(second.historyCallCountBefore, 1)
  assert.equal(result.rounds.length, 3)
  assert.equal(result.toolCallCount, 2)
  assert.equal(result.toolTurns, 2)
  assert.equal(result.explicitModelRounds, 2)
  assert.equal(result.syntheticFinalReplyRound.kind, 'synthetic-final-reply')
  assert.equal(result.syntheticFinalReplyRound.outputTokens, 0)
  assert.equal(result.syntheticFinalReplyRound.historyCallCountBefore, 2)
  assert.equal(result.rounds[2].historyTokens, count(
    `[{"call":{"name":"search","args":${firstArgs}},"result":${JSON.stringify(firstText)}},{"call":{"name":"read","args":${JSON.stringify(secondArgs)}},"result":${JSON.stringify(secondText)}}]`,
  ))
  assert.equal(result.argsResults.argsTokens, count(firstArgs) + count(JSON.stringify(secondArgs)))
  assert.equal(result.argsResults.resultTokens, count(firstText) + count(secondText))
  assert.equal(result.cold.modelInputTokens, result.rounds.reduce((sum, round) => sum + round.inputTokens, 0))
  assert.equal(result.cold.modelOutputTokens, first.outputTokens + second.outputTokens)
  assert.equal(result.reuseAnalysis.assumedDiscount, 0.5)
  assert.equal(result.reuseAnalysis.discountedStaticTokens, injected * 2)
  assert.equal(result.reuseAnalysis.carriedHistoryTokens, result.cold.carriedHistoryTokens)
  assert.match(result.scope.excluded.join(' '), /provider request\/response envelopes/)
  assert.deepEqual(meter.finish(), result)
  assert.throws(() => meter.turn([]), /after meter\.finish/)
})

test('accepts an encoding name and rejects malformed arguments', () => {
  const meter = createMeter({
    encoding: 'cl100k_base',
    definitions: [],
    guidance: '',
    project: () => ({}),
  })
  assert.throws(() => meter.turn([{ name: 'tool', args: '{bad', text: '' }]), /valid JSON/)
  assert.equal(meter.finish().schemaTokens.array, count('[]'))
})
