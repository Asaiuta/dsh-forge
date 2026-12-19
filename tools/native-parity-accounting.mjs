import { createRequire } from 'node:module'

const require = createRequire(import.meta.url)
const { getEncoding } = require('js-tiktoken')

const tokenCount = (encoding, text) => encoding.encode(text).length
const copyJson = value => JSON.parse(JSON.stringify(value))

function jsonClone(value, label) {
  let serialized
  try { serialized = JSON.stringify(value) } catch (error) {
    throw new TypeError(`${label} must be JSON serializable: ${error.message}`)
  }
  if (serialized === undefined) throw new TypeError(`${label} must be JSON serializable`)
  return JSON.parse(serialized)
}

function parseArgs(args, callIndex) {
  let argsText
  let value
  if (typeof args === 'string') {
    argsText = args
    try { value = JSON.parse(args) } catch (error) {
      throw new TypeError(`calls[${callIndex}].args must be valid JSON: ${error.message}`)
    }
  } else if (args !== null && typeof args === 'object' && !Array.isArray(args)) {
    argsText = JSON.stringify(args)
    if (argsText === undefined) throw new TypeError(`calls[${callIndex}].args must be JSON serializable`)
    value = JSON.parse(argsText)
  } else {
    throw new TypeError(`calls[${callIndex}].args must be an object or a JSON object string`)
  }
  if (value === null || typeof value !== 'object' || Array.isArray(value)) {
    throw new TypeError(`calls[${callIndex}].args must encode a JSON object`)
  }
  return argsText
}

function serializeCallPayload(calls) {
  return `[${calls.map(call => `{"name":${JSON.stringify(call.name)},"args":${call.argsText}}`).join(',')}]`
}

function serializeHistory(history) {
  return `[${history.map(call => `{"call":{"name":${JSON.stringify(call.name)},"args":${call.argsText}},"result":${JSON.stringify(call.text)}}`).join(',')}]`
}

/**
 * Create offline synthetic accounting. Counts are js-tiktoken component counts;
 * no session data is read, and no provider envelope or prose is inferred.
 * @param {object} options
 * @param {string|{ encode(text: string): { length: number } }} options.encoding Encoding name or tokenizer instance.
 * @param {object[]} options.definitions DSH tool definitions.
 * @param {string} options.guidance Exact rendered guidance text.
 * @param {(definition: object) => object} options.project Actual DSH schema projector.
 * @param {number} [options.reuseDiscount=0] Hypothetical saved fraction (0..1) on repeated schema+guidance.
 */
export function createMeter({ encoding, definitions, guidance, project, reuseDiscount = 0 } = {}) {
  const tokenizer = typeof encoding === 'string' ? getEncoding(encoding) : encoding
  if (!tokenizer || typeof tokenizer.encode !== 'function') {
    throw new TypeError('encoding must be an encoding name or expose encode(text)')
  }
  if (!Array.isArray(definitions)) throw new TypeError('definitions must be an array')
  if (typeof guidance !== 'string') throw new TypeError('guidance must be a string')
  if (typeof project !== 'function') throw new TypeError('project must be DSH schema projection function')
  if (!Number.isFinite(reuseDiscount) || reuseDiscount < 0 || reuseDiscount > 1) {
    throw new RangeError('reuseDiscount must be a finite fraction from 0 through 1')
  }

  const schemas = definitions.map((definition, index) => {
    const projected = project(definition)
    if (projected && typeof projected.then === 'function') {
      throw new TypeError(`project(definitions[${index}]) must be synchronous`)
    }
    if (projected === null || typeof projected !== 'object' || Array.isArray(projected)) {
      throw new TypeError(`project(definitions[${index}]) must return a schema object`)
    }
    return jsonClone(projected, `project(definitions[${index}])`)
  })
  const schemaTexts = schemas.map(schema => JSON.stringify(schema))
  const schemaItems = schemas.map((schema, index) => ({
    name: typeof schema.name === 'string' ? schema.name : null,
    tokens: tokenCount(tokenizer, schemaTexts[index]),
    bytes: Buffer.byteLength(schemaTexts[index]),
  }))
  const schemaArrayText = JSON.stringify(schemas)
  const schemaArrayTokens = tokenCount(tokenizer, schemaArrayText)
  const guidanceTokens = tokenCount(tokenizer, guidance)
  const injectionTokens = schemaArrayTokens + guidanceTokens
  const turns = []
  const history = []
  let finished

  function appendTurn(calls) {
    if (!Array.isArray(calls)) throw new TypeError('meter.turn(calls) requires an array')
    const normalized = calls.map((call, index) => {
      if (call === null || typeof call !== 'object' || Array.isArray(call)) {
        throw new TypeError(`calls[${index}] must be an object`)
      }
      if (typeof call.name !== 'string' || !call.name) {
        throw new TypeError(`calls[${index}].name must be a non-empty string`)
      }
      if (typeof call.text !== 'string') throw new TypeError(`calls[${index}].text must be the rendered result string`)
      return { name: call.name, argsText: parseArgs(call.args, index), text: call.text }
    })
    const historyTokens = history.length ? tokenCount(tokenizer, serializeHistory(history)) : 0
    const callStats = normalized.map(call => {
      const argsTokens = tokenCount(tokenizer, call.argsText)
      const resultTokens = tokenCount(tokenizer, call.text)
      return {
        name: call.name,
        argsTokens,
        resultTokens,
        argsAndResultTokens: argsTokens + resultTokens,
        syntheticCallPayloadTokens: tokenCount(tokenizer, serializeCallPayload([call])),
      }
    })
    const outputText = normalized.length ? serializeCallPayload(normalized) : ''
    const round = {
      index: turns.length + 1,
      kind: 'explicit-tool-turn',
      toolCalls: normalized.length,
      callStats,
      historyCallCountBefore: history.length,
      historyTokens,
      injectedTokens: { schemaArrayTokens, guidanceTokens, total: injectionTokens },
      inputTokens: injectionTokens + historyTokens,
      outputTokens: outputText ? tokenCount(tokenizer, outputText) : 0,
    }
    turns.push(round)
    history.push(...normalized)
    return round
  }

  function finish() {
    if (finished) return copyJson(finished)
    const historyTokens = history.length ? tokenCount(tokenizer, serializeHistory(history)) : 0
    const finalRound = {
      index: turns.length + 1,
      kind: 'synthetic-final-reply',
      toolCalls: 0,
      callStats: [],
      historyCallCountBefore: history.length,
      historyTokens,
      injectedTokens: { schemaArrayTokens, guidanceTokens, total: injectionTokens },
      inputTokens: injectionTokens + historyTokens,
      outputTokens: 0,
      outputScope: 'zero: no assistant reply text was supplied',
    }
    const rounds = [...turns, finalRound]
    const toolCallCount = turns.reduce((sum, turn) => sum + turn.toolCalls, 0)
    const argsTokens = sumCallStat(turns, 'argsTokens')
    const resultTokens = sumCallStat(turns, 'resultTokens')
    const modelInputTokens = rounds.reduce((sum, round) => sum + round.inputTokens, 0)
    const modelOutputTokens = rounds.reduce((sum, round) => sum + round.outputTokens, 0)
    const carriedHistoryTokens = rounds.reduce((sum, round) => sum + round.historyTokens, 0)
    const freshStaticTokens = rounds.length * injectionTokens
    const discountedStaticTokens = rounds.reduce((sum, _round, index) => {
      return sum + injectionTokens * (index === 0 ? 1 : 1 - reuseDiscount)
    }, 0)

    finished = {
      schemas: copyJson(schemas),
      schemaTokens: {
        perDefinition: schemaItems,
        sumOfSingles: schemaItems.reduce((sum, item) => sum + item.tokens, 0),
        array: schemaArrayTokens,
        arrayBytes: Buffer.byteLength(schemaArrayText),
      },
      guidanceTokens,
      injectionPerModelRound: { schemaArrayTokens, guidanceTokens, total: injectionTokens },
      toolCallCount,
      toolTurns: turns.filter(turn => turn.toolCalls > 0).length,
      explicitModelRounds: turns.length,
      syntheticFinalReplyRound: finalRound,
      rounds,
      argsResults: {
        calls: toolCallCount,
        argsTokens,
        resultTokens,
        totalTokens: argsTokens + resultTokens,
      },
      cold: {
        modelInputTokens,
        modelOutputTokens,
        totalTokens: modelInputTokens + modelOutputTokens,
        freshStaticTokens,
        carriedHistoryTokens,
      },
      reuseAnalysis: {
        assumedDiscount: reuseDiscount,
        basis: 'Discount applies only to schema+guidance after the first synthetic model round; history remains fully carried. Illustrative only, not cached provider usage or billing.',
        freshStaticTokens,
        carriedHistoryTokens,
        discountedStaticTokens,
        hypotheticalModelInputTokens: discountedStaticTokens + carriedHistoryTokens,
        hypotheticalSavedInputTokens: freshStaticTokens - discountedStaticTokens,
      },
      scope: {
        modelInput: 'per-round schema array + guidance + complete prior synthetic tool call/result history',
        modelOutput: 'synthetic JSON tool-call payloads only; final reply output is zero because no reply text was supplied',
        excluded: ['user prose', 'assistant prose', 'provider request/response envelopes and their tokens'],
        historyEncoding: 'JSON array of {call:{name,args},result} records; raw JSON args strings are preserved',
        counts: 'js-tiktoken component counts; not provider tokenizer or billed usage',
      },
    }
    return copyJson(finished)
  }

  return {
    turn(calls) {
      if (finished) throw new Error('cannot add a turn after meter.finish()')
      return copyJson(appendTurn(calls))
    },
    finish,
  }
}

function sumCallStat(turns, field) {
  return turns.reduce((sum, turn) => sum + turn.callStats.reduce((roundSum, call) => roundSum + call[field], 0), 0)
}
