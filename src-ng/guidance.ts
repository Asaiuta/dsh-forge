/**
 * The ng guidance section: bullet routing rules, target ≤200 tokens
 * (spec §0). Registered as one systemPrompt section; dsh-ops's markdown table
 * style measured 644 tok and was rejected.
 *
 * @module dsh-forge-ng/guidance
 */

export const NG_GUIDANCE_SECTION = 'plugin:dsh-forge-ng'
export const NG_GUIDANCE_ORDER = 130

export const NG_GUIDANCE = [
  'dsh-forge-ng tools:',
  '- Search: forge_search what=name (fuzzy filename), what=path (glob patterns), what=content (text; mode=plain for literal, mode=regex for Rust regex, patterns=[...] for 2-16 literal OR).',
  '- Read: forge_read path=<file> (offset=<line> continues an incomplete page); path=<file>#<Symbol> reads one definition; files=[{path,...}] batches 1-20 files.',
  '- Edit: forge_edit {path, steps:[{find,replaceWith},...]} batches 1-50 changes in ONE call; match=literal for exact substrings; files=[{path,steps}] edits several files in one batch; pass revision from forge_read to make the write content-bound.',
  '- Symbols: forge_symbols view=definitions locates; view=outline lists one file; references are candidates, not rename-proof.',
  '- File write ops: forge_file action=create|remove|move (remove/move need the revision from forge_read).',
  '- Governance: forge_govern action=discover (or any history/rollback/trace/project call) mounts the full schemas on the next step.',
].join('\n')
