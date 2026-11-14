/** Inspect a private audit file; this command never replays tools or calls a model. */
import fs from 'node:fs'
import { verifyAudit } from '../src/harnessmm.ts'

if (!(process.argv.length === 3 || process.argv.length === 5 && process.argv[3] === '--requests')) {
  throw new Error('Usage: node --experimental-transform-types scripts/verify-harnessmm.mjs <audit.jsonl> [--requests <complete-turn-adapter-ledger.json>]')
}
const lines = fs.readFileSync(process.argv[2], 'utf8').trim().split('\n').filter(Boolean)
const requests = process.argv[4] ? JSON.parse(fs.readFileSync(process.argv[4], 'utf8')) : undefined
if (requests !== undefined && !Array.isArray(requests)) throw new Error('Request ledger must be a complete turn-scoped JSON array of {role,requestHash}')
const { events, certificates, closed } = verifyAudit(lines.map(JSON.parse), requests)
const count = type => events.filter(event => event.type === type).length
console.log(JSON.stringify({ valid: true, closed, slowCallbacksForwarded: count('slow-start'), selectorCalls: count('selector-start'),
  substitutionsScheduled: count('substitute'), certificates, usageRecords: count('usage'), requestLedgerCompared: requests !== undefined,
  authors: count('author'), authorsSkipped: count('author-skipped'), authorsRejected: count('author-rejected'),
  note: 'Local causal evidence; an optional adapter ledger is caller-supplied and must be complete. Neither is provider HTTP or billing accounting.' }, null, 2))
