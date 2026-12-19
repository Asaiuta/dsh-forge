#!/usr/bin/env node
/**
 * Extract only per-step numeric token usage and tool-name counts from one
 * explicitly supplied DSH session file. Never emits arguments or message text.
 *
 * Usage:
 *   node tools/session-usage-sanitize.mjs <session.v4.jsonl[.zstd]> [--out <new.json>]
 */
import fs from 'node:fs'
import path from 'node:path'
import { createRequire } from 'node:module'
import zlib from 'node:zlib'
import { fileURLToPath } from 'node:url'

const require = createRequire(import.meta.url)
const { getEncoding } = require('js-tiktoken')
const ZSTD_MAGIC = Buffer.from([0x28, 0xb5, 0x2f, 0xfd])
const usageKey = /tokens?$/i
const trackedArgumentFields = new Set(['revision', 'reason', 'teamTaskId', 'match', 'dryRun'])

function countTrackedFields(value, encoding, counts = {}) {
  if (Array.isArray(value)) {
    for (const item of value) countTrackedFields(item, encoding, counts)
    return counts
  }
  if (!value || typeof value !== 'object') return counts
  for (const [key, child] of Object.entries(value)) {
    if (trackedArgumentFields.has(key)) {
      const tokens = encoding.encode(JSON.stringify({ [key]: child })).length
      const row = counts[key] ??= { occurrences: 0, tokens: 0 }
      row.occurrences++
      row.tokens += tokens
    }
    countTrackedFields(child, encoding, counts)
  }
  return counts
}

function readEvents(filename) {
  const bytes = fs.readFileSync(filename)
  const starts = []
  for (let offset = 0; offset <= bytes.length - ZSTD_MAGIC.length;) {
    const at = bytes.indexOf(ZSTD_MAGIC, offset)
    if (at < 0) break
    starts.push(at)
    offset = at + ZSTD_MAGIC.length
  }
  const text = starts.length
    ? starts.map((start, index) => {
      const end = starts[index + 1] ?? bytes.length
      try { return zlib.zstdDecompressSync(bytes.subarray(start, end)).toString('utf8') }
      catch { return '' }
    }).join('\n')
    : bytes.toString('utf8')

  const events = []
  for (const line of text.split(/\r?\n/)) {
    if (!line.trim()) continue
    try { events.push(JSON.parse(line)) } catch { /* Ignore a torn final record. */ }
  }
  return events
}

function numericUsage(usage) {
  if (!usage || typeof usage !== 'object' || Array.isArray(usage)) return {}
  return Object.fromEntries(Object.entries(usage)
    .filter(([key, value]) => usageKey.test(key) && Number.isFinite(value) && value >= 0))
}

export function summarizeUsageEvents(events, encodingName = 'o200k_base', maxEvents = Infinity) {
  const encoding = getEncoding(encodingName)
  if (!(maxEvents === Infinity || Number.isSafeInteger(maxEvents) && maxEvents > 0)) {
    throw new RangeError('maxEvents must be a positive safe integer')
  }
  const ordered = [...events].sort((a, b) => (a.seq ?? 0) - (b.seq ?? 0)).slice(0, maxEvents)
  const steps = []
  const calls = new Map()
  const trackedFieldTotals = {}
  const trackedFieldByTool = {}
  let current

  for (const [eventIndex, event] of ordered.entries()) {
    const data = event?.data
    if (event?.type === 'assistant/message' && data?.usage) {
      const usage = numericUsage(data.usage)
      current = {
        index: steps.length + 1,
        sourceEventIndex: eventIndex + 1,
        ...(Number.isSafeInteger(data.turn) ? { turn: data.turn } : {}),
        ...(Number.isSafeInteger(data.step) ? { hostStep: data.step } : {}),
        usage,
        contextInputTokens: (usage.inputTokens ?? 0) + (usage.cacheReadTokens ?? 0),
        outputTokens: usage.outputTokens ?? 0,
        toolNames: {},
        toolCallCount: 0,
        toolCallPayloadTokensEstimate: 0,
        toolCallPayloadTokensByTool: {},
        toolArgumentTokensByTool: {},
        toolResultTextTokensEstimate: 0,
        toolResultTextTokensByTool: {},
      }
      steps.push(current)
      continue
    }

    if (event?.type === 'tool/call' && current) {
      const name = typeof data?.name === 'string' ? data.name : 'unknown'
      current.toolNames[name] = (current.toolNames[name] ?? 0) + 1
      current.toolCallCount++
      const argument = data?.arguments ?? data?.input ?? {}
      let parsedArgument = argument
      if (typeof argument === 'string') {
        try { parsedArgument = JSON.parse(argument) } catch { /* Keep the original string in the estimate. */ }
      }
      for (const [field, stat] of Object.entries(countTrackedFields(parsedArgument, encoding))) {
        const total = trackedFieldTotals[field] ??= { occurrences: 0, tokens: 0 }
        total.occurrences += stat.occurrences
        total.tokens += stat.tokens
        const perTool = trackedFieldByTool[name] ??= {}
        const row = perTool[field] ??= { occurrences: 0, tokens: 0 }
        row.occurrences += stat.occurrences
        row.tokens += stat.tokens
      }
      const callPayload = JSON.stringify({ name, arguments: parsedArgument })
      const callPayloadTokens = encoding.encode(callPayload).length
      current.toolCallPayloadTokensEstimate += callPayloadTokens
      current.toolCallPayloadTokensByTool[name] = (current.toolCallPayloadTokensByTool[name] ?? 0) + callPayloadTokens
      if (typeof data?.callId === 'string') calls.set(data.callId, { step: current, name })
      continue
    }

    if (event?.type === 'tool/result') {
      const message = data?.message
      const call = calls.get(message?.toolCallId)
      if (!call || !Array.isArray(message?.content)) continue
      const text = message.content.map(part => typeof part?.text === 'string' ? part.text : '').join('')
      const estimate = encoding.encode(text).length
      call.step.toolResultTextTokensEstimate += estimate
      call.step.toolResultTextTokensByTool[call.name] = (call.step.toolResultTextTokensByTool[call.name] ?? 0) + estimate
    }
  }

  const eventCountOf = type => ordered.filter(event => event?.type === type).length
  const lifecycleCounts = {
    stepStarts: eventCountOf('step/start'),
    stepEnds: eventCountOf('step/end'),
    assistantMessages: eventCountOf('assistant/message'),
    assistantMessagesWithUsage: steps.length,
    toolCalls: eventCountOf('tool/call'),
    toolResults: eventCountOf('tool/result'),
  }
  const usageKeys = [...new Set(steps.flatMap(step => Object.keys(step.usage)))].sort()
  const totals = Object.fromEntries(usageKeys.map(key => [key, steps.reduce((sum, step) => sum + (step.usage[key] ?? 0), 0)]))
  totals.contextInputTokens = steps.reduce((sum, step) => sum + step.contextInputTokens, 0)
  totals.toolCallCount = steps.reduce((sum, step) => sum + step.toolCallCount, 0)
  totals.toolCallPayloadTokensEstimate = steps.reduce((sum, step) => sum + step.toolCallPayloadTokensEstimate, 0)
  totals.toolResultTextTokensEstimate = steps.reduce((sum, step) => sum + step.toolResultTextTokensEstimate, 0)
  const byTool = {}
  for (const step of steps) for (const [name, count] of Object.entries(step.toolNames)) {
    const item = byTool[name] ??= { calls: 0, steps: 0, toolCallPayloadTokensEstimate: 0, resultTextTokensEstimate: 0 }
    item.calls += count
    item.steps++
    item.toolCallPayloadTokensEstimate += step.toolCallPayloadTokensByTool[name] ?? 0
    item.resultTextTokensEstimate += step.toolResultTextTokensByTool[name] ?? 0
  }
  const rank = key => [...steps].sort((a, b) => (b[key] ?? 0) - (a[key] ?? 0)).slice(0, 20)
    .map(step => ({ index: step.index, value: step[key] ?? 0, toolNames: step.toolNames }))

  return {
    encoding: encodingName,
    privacy: 'Only numeric usage fields, step indexes, tool names/counts, and token estimates are emitted. Argument values and message text are never emitted.',
    eventCount: ordered.length,
    lifecycleCounts,
    stepCount: steps.length,
    totals,
    byTool,
    trackedArgumentFieldTokens: { totals: trackedFieldTotals, byTool: trackedFieldByTool },
    topInputSteps: rank('contextInputTokens'),
    topOutputSteps: rank('outputTokens'),
    topResultSteps: rank('toolResultTextTokensEstimate'),
    steps,
    notes: [
      'contextInputTokens = inputTokens + cacheReadTokens when both fields exist; confirm provider semantics before billing calculations.',
      'toolResultTextTokensEstimate is a local o200k_base estimate, not provider usage.',
      'Usage input is full request context, not the marginal tokens added by that step.',
    ],
  }
}

function parseArgs(argv) {
  const [filename, ...rest] = argv
  if (!filename || filename.startsWith('--')) throw new Error('usage: node tools/session-usage-sanitize.mjs <session file> [--max-events <N>] [--out <new.json>]')
  const options = { filename: path.resolve(filename), output: undefined, maxEvents: Infinity }
  for (let i = 0; i < rest.length; i++) {
    if (rest[i] === '--out' && rest[i + 1]) {
      options.output = path.resolve(rest[++i])
      continue
    }
    if (rest[i] === '--max-events' && rest[i + 1]) {
      options.maxEvents = Number(rest[++i])
      if (!Number.isSafeInteger(options.maxEvents) || options.maxEvents < 1) throw new Error('--max-events must be a positive safe integer')
      continue
    }
    throw new Error(`unknown or incomplete option: ${rest[i]}`)
  }
  return options
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const options = parseArgs(process.argv.slice(2))
  const report = summarizeUsageEvents(readEvents(options.filename), 'o200k_base', options.maxEvents)
  const text = `${JSON.stringify(report, null, 2)}\n`
  if (options.output) fs.writeFileSync(options.output, text, { flag: 'wx' })
  else process.stdout.write(text)
}
