/**
 * The ng guidance section: bullet routing rules, target ≤200 tokens
 * (spec §0). Registered as one systemPrompt section; the rejected alternative
 * was a full markdown table at 644 tok.
 *
 * @module dsh-forge-ng/guidance
 */

export const NG_GUIDANCE_SECTION = 'plugin:dsh-forge-ng'
export const NG_GUIDANCE_ORDER = 130

export const NG_GUIDANCE = [
  'dsh-forge-ng tools:',
  '- Search: forge_search what=name (fuzzy filename), what=path (glob), what=content (plain/regex/fuzzy, patterns literal OR). multiline=true with plain/regex spans lines. scanComplete=false means lower-bound totals; displayTruncated marks omitted rows.',
  '- Read: forge_read path=<file> streams text; path#Symbol selects a definition; format=hex inspects bytes, auto reads CSV/TSV/DOCX/PDF. Follow returned nextOffset/nextCharOffset. files batches text with per-item errors.',
  '- Edit: forge_edit {path,steps:[{find,replaceWith},...]} or files=[{path,steps}] for batches; revision pins content. dryRun=true previews without writes. Directory literals use path/pattern/replacement/glob; scope limits reject the entire plan.',
  '- Symbols: forge_symbols view=definitions locates; view=outline lists one file; references are candidates, not rename-proof.',
  '- Files: forge_file action=stat|copy|create|remove|move; stat gives hash/metadata without content, copy/remove/move need revision.',
  '- Governance: forge_govern action=discover (or any history/rollback/trace/project call) mounts the full schemas on the next step.',
].join('\n')
