/** Lossless public instruction projection for the optional selector. */
import { canonical, hash } from './harnessmm-graph.ts'
import type { Candidate } from './harnessmm.ts'

export interface HarnessMessage { role: string; source?: { kind: string; plugin?: unknown }; content: unknown; toolCallId?: string }
const USER_SOURCES = new Set(['user', 'user-rpc', 'runtime-context', 'time-context', 'skill-catalog'])

/** Compaction is an execution boundary, regardless of the selected summarizer. */
export function compactionFingerprint(messages: HarnessMessage[]): string | undefined {
  const checkpoints = messages.filter(message => message.source?.kind === 'compact-checkpoint'
    || message.source?.kind === 'plugin' && message.source.plugin === 'compact')
  return checkpoints.length ? hash(checkpoints) : undefined
}

/** Unknown sources or non-text instructions defer instead of silently dropping constraints. */
export function selectorPayload(messages: HarnessMessage[], candidates: readonly Candidate[], tools: Array<{ name: string; [key: string]: unknown }>): string | undefined {
  const instructions = []
  let hasTask = false
  for (const message of messages) {
    if (message.role === 'assistant' || message.role === 'tool') continue
    if (!['system', 'developer', 'user'].includes(message.role)) return
    const source = message.source?.kind
    if (message.role === 'user') {
      if (!source || !USER_SOURCES.has(source)) return
      if (source === 'user' || source === 'user-rpc') hasTask = true
    }
    if (!Array.isArray(message.content) || message.content.some(block => block?.type !== 'text' || typeof block.text !== 'string')) return
    instructions.push({ role: message.role, text: message.content.map(block => block.text).join('') })
  }
  if (!hasTask) return
  const receipts = new Map<string, Candidate['predecessors'][number]>()
  const projected = candidates.map(candidate => ({ id: candidate.id, action: candidate.action,
    predecessors: candidate.predecessors.map(receipt => { const key = hash(receipt); receipts.set(key, receipt); return key }) }))
  const names = new Set(candidates.map(candidate => candidate.action.name))
  const schemas = tools.filter(tool => names.has(tool.name))
  if (schemas.length !== names.size) return
  // Stable task/schema prefix precedes changing execution evidence; nested JSON stays canonical.
  const payload = `{"instructions":${canonical(instructions)},"tools":${canonical(schemas)},"receipts":${canonical(Object.fromEntries(receipts))},"candidates":${canonical(projected)}}`
  return Buffer.byteLength(payload) <= 32768 ? payload : undefined
}

/** A request identity for comparing audit boundaries with a separately collected adapter ledger. */
export function requestFingerprint(request: { provider: string; model: string; messages: HarnessMessage[]; tools?: unknown[] }): string {
  return hash({ provider: request.provider, model: request.model, messages: request.messages, tools: request.tools ?? [] })
}
