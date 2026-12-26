/**
 * Copy for the settings page.
 *
 * Two rules, both learned the hard way on other plugin pages:
 *
 *  - Controls keep concise labels. Necessary secondary explanations belong in
 *    accessible info tooltips, not permanent helper paragraphs. Consequential
 *    choices retain explicit outcome wording.
 *  - A failure gets the shortest sentence that names what to fix. The host's own
 *    messages are already that shape, so they are shown verbatim rather than
 *    wrapped in an apology.
 *
 * @module dsh-forge/client/locales
 */

/** Dictionary namespace owned by this page. */
export const NS = 'settings.forge'

const zh = {
  // The page's name, used verbatim for the settings-section entry, the page
  // heading and the plugin row (the same string in all three, which is what
  // `dsh-blackhole` does — a slot label that differs from the heading it opens
  // reads as two different pages). `summary` is the row's one-liner, not a name.
  title: 'DSH-Forge-NG',
  summary: 'Rust 检索与施工治理（forge-core sidecar）',
  statusCommand: '注册 /forge-ng-status 状态命令',
  hideBuiltinTools: '可替代时隐藏内置 read / glob / grep / edit / write',
  save: '保存',
  discard: '放弃',
  saved: '已保存',
  loading: '读取中…',
  ledgerTitle: '台账',
  ledgerSummary: '施工批次、快照 diff 与检查记录',
}

const en = {
  title: 'DSH-Forge-NG',
  summary: 'Rust retrieval and construction governance (forge-core sidecar)',
  statusCommand: 'Register the /forge-ng-status command',
  hideBuiltinTools: 'Hide built-in read / glob / grep / edit / write when replaceable',
  save: 'Save',
  discard: 'Discard',
  saved: 'Saved',
  loading: 'Loading…',
  ledgerTitle: 'Ledger',
  ledgerSummary: 'Batches, snapshot diffs and check records',
} satisfies Record<ForgeKey, string>

export type ForgeKey = keyof typeof zh

declare module '@deepseek-ai/dsh-client-ui-slots' {
  interface LocaleNamespaceMap {
    [NS]: ForgeKey
  }
}

export { zh, en }
