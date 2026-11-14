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
  governPack: '注册治理包（history / rollback / trace / project）',
  statusCommand: '注册 /forge-ng-status 状态命令',
  hideBuiltinTools: '可替代时隐藏内置 read / glob / grep / edit / write',
  harnessmm: 'HarnessMM',
  harnessmmInfo: 'HarnessMM 信息',
  harnessmmHint: '开关与候选选择即时保存。关闭会丢弃未执行图，不撤销已完成的写入。建议在任务之间切换。',
  harnessmmSelector: '候选选择',
  harnessmmSelectorAbstain: '交还主模型',
  harnessmmSelectorModel: '模型选择（额外请求）',
  harnessmmSelectorInfo: '候选选择信息',
  harnessmmSelectorHint: '多个候选同时就绪时，交还主模型，或使用当前模型额外请求一次选择，产生费用。唯一候选直接执行。选择后立即保存。',
  harnessmmOn: '已开启',
  harnessmmOff: '已关闭',
  harnessmmPending: '已保存，等待生效…',
  harnessmmUnavailable: '请更新并重新加载 Forge 插件',
  harnessmmPendingError: '开关尚未生效，请检查插件状态或重新加载插件',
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
  governPack: 'Register the governance pack (history / rollback / trace / project)',
  statusCommand: 'Register the /forge-ng-status command',
  hideBuiltinTools: 'Hide built-in read / glob / grep / edit / write when replaceable',
  harnessmm: 'HarnessMM',
  harnessmmInfo: 'HarnessMM information',
  harnessmmHint: 'The switch and candidate policy save immediately. Turning off discards pending graphs, not completed writes. Change between tasks.',
  harnessmmSelector: 'Candidate selection',
  harnessmmSelectorAbstain: 'Return to main model',
  harnessmmSelectorModel: 'Model selection (extra request)',
  harnessmmSelectorInfo: 'Candidate selection information',
  harnessmmSelectorHint: 'With multiple ready candidates, return to the main model or make an extra, billable selection request using the current model. A single candidate runs directly. Changes save immediately.',
  harnessmmOn: 'On',
  harnessmmOff: 'Off',
  harnessmmPending: 'Saved, applying…',
  harnessmmUnavailable: 'Update and reload the Forge plugin',
  harnessmmPendingError: 'The change is not active yet. Check the plugin status or reload it.',
  save: 'Save',
  discard: 'Discard',
  saved: 'Saved',
  loading: 'Loading…',
  ledgerTitle: 'Ledger',
  ledgerSummary: 'Batches, snapshot diffs and check records',
}

export type ForgeKey = keyof typeof zh

export { zh, en }
