/**
 * The ng guidance section: bullet routing rules, target ≤200 tokens
 * (spec §0). Registered as one systemPrompt section; the rejected alternative
 * was a full markdown table at 644 tok.
 *
 * @module dsh-forge-ng/guidance
 */

export const NG_GUIDANCE_SECTION = 'plugin:dsh-forge-ng'
export const NG_GUIDANCE_ORDER = 130

export function createNgGuidance(dynamic: boolean, hasBash: boolean): string {
  const lines = [
    '- Prefer one forge_query batch over parallel calls. Chain dependent steps with |. search("x") | groupBy(path) | top(10). Check completeness. Static analysis cannot prove absence.',
    '- forge_edit batches 64 files × 100 steps atomically. Commits need reason. Check written. Resolve tickets with forge_resolve.',
  ]
  lines.push(dynamic
    ? '- Load extras with forge_discover.'
    : '- Extensions: forge_file, forge_history, forge_rollback, forge_project.')
  if (hasBash) lines.push('- In forge_bash use set -o pipefail and bound output.')
  return lines.join('\n')
}
