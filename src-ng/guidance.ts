/**
 * The ng guidance section: bullet routing rules, target ≤200 tokens
 * (spec §0). Registered as one systemPrompt section; the rejected alternative
 * was a full markdown table at 644 tok.
 *
 * @module dsh-forge-ng/guidance
 */

export const NG_GUIDANCE_SECTION = 'plugin:dsh-forge-ng'
export const NG_GUIDANCE_ORDER = 130

export function createNgGuidance(hasBash: boolean): string {
  const lines = [
    '- forge_query({ q }) is pure read-only. Batch read/outline/unit/stat/diagnostics/files/search with arrays. Use graph(files=[...]) for exact paths. Chain transforms with |. Check completeness.',
    '- forge_edit batches 64 files × 100 steps atomically. Commits need reason. Create empty files with revision="absent", target="before:1", text=""; overwrite with target="file". Check written.',
    '- Short writes & AST batch rewrites use forge_ops({ cmd }): resolve, commit, move, copy, remove, replace, rollback, recover, rewrite(from=..., ...).',
  ]
  if (hasBash) lines.push('- In forge_bash use set -o pipefail and bound output; read captured slices with forge_query({ q: \'bashOutput("b1", stream="stderr", offset=0, limit=8192)\' }).')
  return lines.join('\n')
}
