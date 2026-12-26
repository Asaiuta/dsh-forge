/**
 * The ng guidance section: bullet routing rules, target ≤200 tokens
 * (spec §0). Registered as one systemPrompt section; the rejected alternative
 * was a full markdown table at 644 tok.
 *
 * @module dsh-forge-ng/guidance
 */

import * as dsl from './dsl.generated.ts'

export const NG_GUIDANCE_SECTION = 'plugin:dsh-forge-ng'
export const NG_GUIDANCE_ORDER = 130

export function createNgGuidance(hasBash: boolean): string {
  const lines = [
    `- forge_query({ q }) is pure read-only. Batch with arrays: ${dsl.batchSources}. Use ${dsl.graphFiles} for exact paths. Chain transforms with |. Check completeness.`,
    '- forge_edit batches 64 files × 100 steps atomically. Use {find,text} for replacement, {target,text} for line edits, {symbol,operation,text?} for AST edits, or {find,operation,text} for text-anchored insert_before/insert_after. Commits need reason; check written.',
    `- Short writes & AST batch rewrites use forge_ops({ cmd }): ${dsl.commands}.`,
  ]
  if (hasBash) lines.push(`- In forge_bash use set -o pipefail and bound output; read captured slices with forge_query({ q: '${dsl.bashOutput}' }). Use check only to archive verification, never for search scope.`)
  return lines.join('\n')
}
