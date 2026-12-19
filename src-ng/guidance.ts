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
    'dsh-forge tools:',
    '- Search: forge_search name/path/content; locate with count/summary/files_with_matches; use patterns OR for 2-16 literals in the same scope/mode; keep context narrow.',
    '- Read: forge_read path/path#Symbol/hex; batch known files (≤20) with symbol/line ranges; shared 32 KiB.',
    '- Edit: forge_edit/forge_edit_lines; batch related files (≤10, 50 steps/file) atomically; revisions are optional, useful for shared/delayed edits; commits need reason.',
    '- Plan: batch independent searches/reads in one response; sequence dependent work. Summary by default; diff on request.',
    '- Other: forge_replace, forge_edit_choice, forge_symbols.'
  ]
  lines.push(dynamic
    ? '- Extensions: call forge_discover for documents/symbol_edit/file_ops/governance.'
    : '- Extensions: forge_read_document, forge_edit_symbol, forge_file, forge_history, forge_rollback, forge_trace.')
  if (hasBash) lines.push('- Bash: forge_bash; pipe related read-only commands, use set -o pipefail and bound output.')
  return lines.join('\n')
}
