/**
 * Page styles, injected once.
 *
 * Every colour, radius and font comes from the shell's own theme variables, for
 * one reason: this page renders inside the shell's Settings panel and inside the
 * plugin manager's row page, so a self-invented grey reads as a foreign artifact
 * in one theme and as an unreadable one in the other.
 *
 * The tokens are **not** all in one namespace: semantic colours are
 * `--dsw-alias-*` (`bg-layer-1/2`, `border-l2`, `label-primary/secondary/tertiary`,
 * `state-error-primary`), while the scalars are unprefixed (`--radius-lg/xl/2xl`).
 * `--dsw-radius-*` has zero definitions — a `var()` on it silently resolves to
 * the property's initial value, which looks like a design decision.
 *
 * The card frame (18px padding, `radius-2xl`, `border-l2` hairline on
 * `bg-layer-1`) matches `dsh-custom-header` and `dsh-blackhole`, so plugin pages
 * in the same panel line up.
 *
 * @module dsh-forge/client/styles
 */

const STYLE_ID = 'dsh-forge-page'

const CSS = `
.dfg-root{display:flex;flex-direction:column;gap:18px;font-size:13px;color:var(--dsw-alias-label-primary)}
.dfg-head{display:flex;flex-direction:column;gap:4px}
.dfg-title{margin:0;font-size:18px;font-weight:600;line-height:1.3}
.dfg-card{display:flex;flex-direction:column;gap:16px;padding:18px;border-radius:var(--radius-2xl,16px);border:1px solid var(--dsw-alias-border-l2);background:var(--dsw-alias-bg-layer-1)}
.dfg-field{display:flex;flex-direction:column;gap:8px}
.dfg-label{font-size:13px;font-weight:500;line-height:1.4}
.dfg-checks{display:flex;align-items:center;gap:18px;flex-wrap:wrap}
.dfg-mono{font-family:var(--font-mono,ui-monospace,SFMono-Regular,Menlo,Consolas,monospace);font-size:12px;color:var(--dsw-alias-label-secondary)}
.dfg-footer{display:flex;align-items:center;gap:10px;flex-wrap:wrap}
.dfg-harness{display:flex;flex-direction:column;gap:12px;padding-top:20px;border-top:1px solid var(--dsw-alias-border-l2)}
.dfg-setting-row,.dfg-setting-label{display:flex;align-items:center;gap:8px;min-width:0}
.dfg-toggle{display:flex;align-items:center;gap:8px}
.dfg-toggle input{margin:0}
.dfg-selector-row{flex-wrap:wrap;justify-content:space-between}
button.dfg-info{display:inline-flex;align-items:center;justify-content:center;flex:none;width:28px;height:28px;padding:0;border:0;border-radius:var(--radius-sm,4px);background:transparent;color:var(--dsw-alias-label-secondary);cursor:pointer}
button.dfg-info:hover{background:var(--dsw-alias-interactive-bg-hover)}
.dfg-select{box-sizing:border-box;max-width:100%;min-height:32px;padding:4px 8px;font:inherit;border:1px solid var(--dsw-alias-border-l2);border-radius:var(--radius-lg,8px);color:inherit;background:var(--dsw-alias-bg-layer-1)}
.dfg-select:disabled{opacity:.5}
.dfg-root :is(button,input,select):focus-visible{outline:2px solid var(--dsw-alias-label-secondary);outline-offset:2px}
.dfg-sr-only{position:absolute;width:1px;height:1px;padding:0;margin:-1px;overflow:hidden;clip-path:inset(50%);white-space:nowrap;border:0}
.dfg-status{margin:0;font-size:12px;line-height:1.5;color:var(--dsw-alias-label-tertiary)}
.dfg-error{margin:0;font-size:12px;line-height:1.5;color:var(--dsw-alias-state-error-primary)}
.dfg-ledger{display:flex;flex-direction:column;gap:8px;padding:12px 14px;font-size:12px;color:var(--dsw-alias-label-primary)}
.dfg-ledger-head{display:flex;align-items:center;justify-content:space-between;gap:8px}
.dfg-ledger-count{font-size:12px;color:var(--dsw-alias-label-secondary)}
.dfg-ledger-path{margin:0;font-size:11px;color:var(--dsw-alias-label-tertiary);overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.dfg-ledger-meta{font-size:11px;color:var(--dsw-alias-label-tertiary)}
.dfg-link{font:inherit;font-size:12px;color:var(--dsw-alias-label-secondary);background:none;border:0;padding:0;cursor:pointer}
.dfg-link:disabled{opacity:.5;cursor:default}
.dfg-badge{font-size:11px;padding:0 6px;border-radius:999px;border:1px solid var(--dsw-alias-border-l2);color:var(--dsw-alias-label-secondary)}
.dfg-node{display:flex;flex-direction:column;gap:4px}
.dfg-node-head{display:flex;align-items:center;justify-content:space-between;gap:8px;min-width:0}
.dfg-node-file{font-size:12px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.dfg-diff{margin:0;padding:8px;border-radius:var(--radius-lg,10px);background:var(--dsw-alias-bg-layer-2);font-family:var(--font-mono,ui-monospace,SFMono-Regular,Menlo,Consolas,monospace);font-size:11px;line-height:1.5;white-space:pre;overflow:auto;max-height:360px}
.dfg-add{color:var(--dsw-alias-label-primary)}
.dfg-del{color:var(--dsw-alias-label-tertiary)}
.dfg-hunk{color:var(--dsw-alias-label-tertiary)}
.dfg-ledger{font-family:inherit;line-height:1.5;container-type:inline-size;gap:8px;flex:1 1 0%;width:100%;height:100%;min-height:0;min-width:0;max-height:100%;box-sizing:border-box;overflow-y:auto;overflow-x:hidden;overscroll-behavior-y:contain;scrollbar-gutter:stable}
.dfg-ledger>*{flex-shrink:0}
.dfg-workspace-tools{min-width:0}
.dfg-workspace-tools>summary{overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.dfg-ledger h3{font:inherit;font-size:13px;font-weight:600;margin:0}
.dfg-ledger label{display:flex;flex-direction:column;gap:4px;min-width:0;color:var(--dsw-alias-label-secondary)}
.dfg-ledger input,.dfg-ledger textarea,.dfg-ledger select,.dfg-ledger button{font:inherit;box-sizing:border-box}
.dfg-ledger textarea,.dfg-ledger select{width:100%;min-width:0;padding:6px 8px;border:1px solid var(--dsw-alias-border-l2);border-radius:var(--radius-sm,4px);color:var(--dsw-alias-label-primary);background:var(--dsw-alias-bg-layer-1)}
.dfg-ledger textarea{min-height:64px;resize:vertical}
.dfg-workbench{display:flex;flex-direction:column;gap:0;min-width:0}
.dfg-project-index{display:grid;grid-template-columns:minmax(0,1fr) auto auto auto;align-items:center;gap:8px;min-width:0;padding-bottom:8px}
.dfg-ledger .dfg-project-picker{height:32px;padding:4px 10px;border-radius:18px;font-size:12px;font-weight:500;min-width:0;text-overflow:ellipsis}
.dfg-project-status{padding:4px 10px;border:1px solid var(--dsw-alias-border-l2);border-radius:18px;white-space:nowrap;font-size:12px;color:var(--dsw-alias-label-secondary)}
.dfg-project-status-active,.dfg-project-status-accepted{color:var(--dsw-alias-state-success-primary,#16864a)}
.dfg-project-status-review{color:var(--dsw-alias-state-warn-primary,#a56a12)}
.dfg-project-tools{display:contents}
.dfg-project-tools>summary{display:flex;align-items:center;justify-content:center;list-style:none;width:28px;height:28px;padding:0!important;border-radius:var(--dsw-radius-sm,4px)}
.dfg-project-tools>summary::-webkit-details-marker{display:none}
.dfg-project-tools>summary:hover{background:var(--dsw-alias-interactive-bg-hover)}
.dfg-project-menu{grid-column:1/-1;display:flex;flex-direction:column;gap:10px;padding:12px;background:var(--dsw-alias-bg-layer-2);border-radius:8px;min-width:0}
.dfg-project-tools:not([open])>.dfg-project-menu{display:none}
.dfg-project-main{display:flex;flex-direction:column;gap:0;min-width:0}
.dfg-report-details[open]>:not(summary),.dfg-plan-tools[open]>:not(summary){margin-block:10px}
.dfg-view-panel{display:flex;flex-direction:column;gap:14px;min-width:0;padding-top:14px}
.dfg-plan-preview{display:flex;flex-direction:column;gap:8px;min-width:0}
.dfg-plan-tasks{display:flex;flex-direction:column;gap:4px;list-style:none;margin:0;padding:0}
.dfg-plan-task{display:flex;align-items:baseline;gap:8px;padding:6px 8px;border:1px solid var(--dsw-alias-border-l2);border-radius:8px;min-width:0}
.dfg-plan-task>.dfg-break{flex:1 1 auto}
.dfg-plan-task.dfg-task-done{opacity:.75}
.dfg-ledger[data-view=git]{overflow-y:hidden}
.dfg-ledger[data-view=git]>.dfg-workbench,.dfg-ledger[data-view=git] .dfg-project-main,.dfg-ledger[data-view=git] #forge-panel-git{flex:1 1 0%;min-height:0}
.dfg-ledger[data-view=git] .dfg-workbench>*,.dfg-ledger[data-view=git] .dfg-project-main>*{flex-shrink:0}
.dfg-git{display:flex;flex-direction:column;flex:1 1 0%;gap:8px;min-width:0;min-height:0}
.dfg-git>*{flex-shrink:0}
.dfg-git-head,.dfg-git-toolbar{display:flex;align-items:center;gap:6px;min-width:0}
.dfg-git-head{min-height:32px;border-bottom:1px solid var(--dsw-alias-border-l2);padding-bottom:6px}
.dfg-git-branch{font-weight:600;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;min-width:0}
.dfg-git-upstream,.dfg-git-scope{font-size:11px;color:var(--dsw-alias-label-secondary);white-space:nowrap}
.dfg-git-head-spacer{flex:1}
.dfg-ledger .dfg-git-host{display:flex;gap:4px;flex:none;height:28px;padding:0 6px;font-size:11px}
.dfg-git-toolbar>span{flex:1;min-width:0}
.dfg-git-browser{display:grid;grid-template-rows:minmax(0,1fr);flex:1 1 0%;gap:12px;min-width:0;min-height:0}
.dfg-git-browser[data-preview=true]{grid-template-rows:minmax(0,2fr) minmax(0,3fr)}
.dfg-git-files,.dfg-git-preview{display:flex;flex-direction:column;min-width:0;min-height:0;overflow:hidden}
.dfg-virtual{flex:1 1 0%;overflow:auto;min-height:0;min-width:0;max-width:100%;overscroll-behavior:contain;scrollbar-gutter:stable;contain:layout paint}
.dfg-virtual:focus-visible{outline:1px solid var(--dsw-alias-label-secondary);outline-offset:-1px}
.dfg-virtual-content{min-width:100%}
.dfg-virtual-row{min-width:0}
.dfg-ledger .dfg-git-row,.dfg-ledger .dfg-git-dirrow,.dfg-ledger .dfg-git-group-head{display:flex;align-items:center;gap:6px;width:100%;height:28px;padding:0 6px;text-align:left;white-space:nowrap;border:0;border-radius:3px;font-size:12px;color:var(--dsw-alias-label-primary)}
.dfg-ledger .dfg-git-group-head{font-weight:600;border-radius:0}
.dfg-ledger .dfg-git-row:hover,.dfg-ledger .dfg-git-dirrow:hover,.dfg-ledger .dfg-git-group-head:hover{background:var(--dsw-alias-interactive-bg-hover)}
.dfg-ledger .dfg-git-row[data-selected=true]{background:var(--dsw-alias-interactive-bg-active,var(--dsw-alias-interactive-bg-hover))}
.dfg-git-name{min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;font-size:12px}
.dfg-git-row>.dfg-git-name{flex:0 1 auto}
.dfg-git-dir{flex:1;min-width:0;overflow:hidden;text-overflow:ellipsis;font-size:11px;color:var(--dsw-alias-label-tertiary)}
.dfg-git-dirname{flex:1;min-width:0;overflow:hidden;text-overflow:ellipsis}
.dfg-git-row>.dfg-glyph,.dfg-git-dirrow>.dfg-glyph{color:var(--dsw-alias-label-secondary);width:14px;height:14px}
.dfg-git-count-pill{flex:none;font-size:11px;font-weight:400;color:var(--dsw-alias-label-secondary);min-width:18px;text-align:center;font-variant-numeric:tabular-nums}
.dfg-git-letter{flex:none;width:14px;text-align:center;font:11px var(--ds-font-family-code,monospace)}
.dfg-git-letter[data-tone=modified]{color:var(--dsw-alias-state-warn-primary,#b47a15)}
.dfg-git-letter[data-tone=added],.dfg-git-add{color:var(--dsw-alias-state-success-primary,#16864a)}
.dfg-git-letter[data-tone=deleted],.dfg-git-del{color:var(--dsw-alias-state-error-primary,#c64242)}
.dfg-git-letter[data-tone=renamed]{color:var(--dsw-alias-state-business-primary,#5387c9)}
.dfg-git-counts{flex:none;display:inline-flex;gap:5px;font-size:11px;font-variant-numeric:tabular-nums}
.dfg-chevron{flex:none;width:12px;text-align:center;font-size:14px;line-height:1;color:var(--dsw-alias-label-tertiary)}
.dfg-chevron[data-open=true]{transform:rotate(90deg)}
.dfg-git-preview{display:flex;flex-direction:column;gap:6px;border-top:1px solid var(--dsw-alias-border-l2);padding-top:6px}
.dfg-git-preview>:not(.dfg-virtual){flex-shrink:0}
.dfg-git-preview>.dfg-git-metadata[open]{max-height:35%;overflow:auto}
.dfg-git-preview-head,.dfg-git-preview-tools,.dfg-git-diff-labels{display:flex;align-items:center;gap:8px;min-width:0}
.dfg-git-preview-head>.dfg-git-name{flex:1;font-weight:600}
.dfg-ledger .dfg-git-preview-tools>button{height:26px;padding:0 6px;font-size:11px}
.dfg-git-diff-labels{justify-content:space-between;font-size:11px;color:var(--dsw-alias-label-secondary)}
.dfg-git-code{font:11px/22px var(--ds-font-family-code,ui-monospace,monospace);border-top:1px solid var(--dsw-alias-border-l2)}
.dfg-git-code>.dfg-virtual-content{width:max-content}
.dfg-git-code .dfg-virtual-row{display:flex;width:100%}
.dfg-git-codecell{display:flex;align-items:center;min-width:100%;height:22px;gap:6px;padding:0 6px}
.dfg-git-codecell code{white-space:pre;font:inherit;flex:1;padding-right:12px;color:var(--dsw-alias-label-primary)}
.dfg-git-codecell[data-kind=add]{background:color-mix(in srgb,var(--dsw-alias-state-success-primary,#16864a) 11%,transparent)}
.dfg-git-codecell[data-kind=del]{background:color-mix(in srgb,var(--dsw-alias-state-error-primary,#c64242) 11%,transparent)}
.dfg-git-lineno{width:4em;flex:none;text-align:right;color:var(--dsw-alias-label-tertiary);font-size:10px;user-select:none}
.dfg-git-sign{width:1em;flex:none;user-select:none;color:var(--dsw-alias-label-secondary)}
.dfg-git-codecell[data-kind=add] .dfg-git-sign{color:var(--dsw-alias-state-success-primary,#16864a)}
.dfg-git-codecell[data-kind=del] .dfg-git-sign{color:var(--dsw-alias-state-error-primary,#c64242)}
.dfg-git-code-split>.dfg-virtual-content{min-width:max(100%,560px)}
.dfg-git-code-split .dfg-virtual-row{display:grid;grid-template-columns:repeat(2,minmax(280px,1fr))}
.dfg-git-code-split .dfg-git-codecell{min-width:0}
.dfg-git-code-split .dfg-git-codecell+div{border-left:1px solid var(--dsw-alias-border-l2)}
.dfg-git-hunk{height:22px;width:100%;grid-column:1/-1;padding:0 8px;background:var(--dsw-alias-interactive-bg-hover);color:var(--dsw-alias-label-tertiary);white-space:pre;overflow:hidden;text-overflow:ellipsis}
.dfg-git-metadata{font-size:11px;color:var(--dsw-alias-label-secondary)}
.dfg-git-metadata pre{white-space:pre-wrap;overflow-wrap:anywhere;font:inherit}
.dfg-token-comment{color:var(--dsw-alias-label-tertiary);font-style:italic}
.dfg-token-keyword{color:var(--dsw-alias-state-business-primary,#4677bb)}
.dfg-token-string{color:var(--dsw-alias-state-success-primary,#16864a)}
.dfg-token-number{color:var(--dsw-alias-state-warn-primary,#ae730e)}
@container (min-width:720px){.dfg-git-browser[data-preview=true]{grid-template-columns:minmax(200px,1fr) minmax(0,2fr);grid-template-rows:minmax(0,1fr)}.dfg-git-preview{border-top:0;border-left:1px solid var(--dsw-alias-border-l2);padding:0 0 0 12px}}
.dfg-ledger [hidden]{display:none!important}
.dfg-view-tabs{min-width:0;overflow:visible;padding:0!important;background:transparent!important;border-radius:0!important;border-bottom:1px solid var(--dsw-alias-border-l2);gap:0!important}
.dfg-view-tabs>[aria-hidden=true]{display:none!important}
.dfg-view-tabs [role=tab]{display:flex;justify-content:center;align-items:center;gap:5px;height:40px;min-width:0;margin:0;padding:0 4px;border-radius:0;border:0;border-bottom:2px solid transparent;background:transparent!important;color:var(--dsw-alias-label-secondary);font-size:12px;font-weight:400;white-space:nowrap}
.dfg-view-tabs [role=tab][aria-selected=true]{border-bottom-color:var(--dsw-alias-label-primary);color:var(--dsw-alias-label-primary);font-weight:600}
.dfg-tab-count{font-size:10px;font-weight:400;color:var(--dsw-alias-label-secondary)}
.dfg-ledger .dfg-icon-button{flex:none;display:inline-flex;align-items:center;justify-content:center;width:28px;height:28px;padding:0;border-radius:6px}
.dfg-glyph{flex:none;vertical-align:middle}
.dfg-row-stats,.dfg-line-counts{display:inline-flex;align-items:center;gap:5px;white-space:nowrap;font-size:11px;font-weight:400;font-variant-numeric:tabular-nums;color:var(--dsw-alias-label-secondary)}
.dfg-row-stats{margin-left:auto;gap:8px;flex:none}
.dfg-count-add{color:var(--dsw-alias-state-success-primary,#16864a)}
.dfg-count-del{color:var(--dsw-alias-state-error-primary,#c64242)}
.dfg-file-group>summary{display:flex;align-items:center;gap:6px;padding:4px 2px;margin-bottom:6px}
.dfg-file-group>summary::before{content:'›';transform:rotate(0deg);font-size:16px}
.dfg-file-group[open]>summary::before{transform:rotate(90deg)}
.dfg-file-entry,.dfg-participant-entry{display:flex;align-items:center;gap:8px;padding:2px;min-width:0}
.dfg-ledger .dfg-file-row,.dfg-ledger .dfg-participant{display:flex;align-items:center;justify-content:flex-start;gap:8px;min-width:0;flex:1;height:auto;padding:4px 0;text-align:left;font-size:12px}
.dfg-file-name,.dfg-participant>span{min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.dfg-file-row>.dfg-glyph,.dfg-participant>.dfg-glyph{color:var(--dsw-alias-label-secondary)}
.dfg-project-info{display:flex;flex-direction:column;gap:16px;padding:2px 4px}
.dfg-project-info h4{font:inherit;font-size:13px;color:var(--dsw-alias-label-secondary);margin:0}
.dfg-project-info .dfg-record-fields{font-size:12px;gap:12px 16px}
.dfg-participants>summary{margin:6px 0}
.dfg-participant-entry{border-radius:5px;background:var(--dsw-alias-interactive-bg-hover);padding:2px 8px;margin-bottom:4px}
.dfg-ledger button:disabled{opacity:.5;cursor:not-allowed}
.dfg-ledger :is(button,input,select,textarea,summary):focus-visible{outline:2px solid var(--dsw-alias-label-secondary);outline-offset:2px}
.dfg-actions{display:flex;align-items:center;gap:8px;flex-wrap:wrap}
.dfg-actions>input:not([type=checkbox]){flex:1 1 120px}
.dfg-filters{display:grid;grid-template-columns:repeat(2,minmax(0,1fr));gap:8px}
.dfg-filters>.dfg-actions{grid-column:1/-1}
.dfg-project,.dfg-task,.dfg-rollback,.dfg-project details{display:flex;flex-direction:column;gap:8px}
.dfg-project,.dfg-rollback{padding-block:12px;border-block:1px solid var(--dsw-alias-border-l2)}
.dfg-sr-only{position:absolute;width:1px;height:1px;padding:0;margin:-1px;overflow:hidden;clip-path:inset(50%);white-space:nowrap;border:0}
.dfg-section-bar{display:flex;align-items:center;gap:8px;flex-wrap:wrap;min-width:0}
.dfg-section-bar h4,.dfg-section-bar>strong{flex:1;min-width:0;margin:0;font-size:14px;font-weight:600}
.dfg-task-list{display:flex;flex-direction:column;gap:12px;min-width:0;padding:0 3px}
.dfg-task-row{display:flex;flex-direction:column;gap:0;min-width:0}
.dfg-task-disclosure{display:grid;grid-template-columns:16px minmax(0,1fr);gap:8px;align-items:start;width:100%;padding:2px 0;border:0;background:transparent;color:var(--dsw-alias-label-primary);text-align:left;cursor:pointer}
.dfg-task-disclosure>.dfg-glyph{margin-top:3px}
.dfg-task-disclosure:hover .dfg-task-title{color:var(--dsw-alias-label-primary);text-decoration:underline;text-underline-offset:3px}
.dfg-task-copy{display:flex;flex-direction:column;gap:2px;min-width:0}
.dfg-task-title{font-size:13px;font-weight:400;line-height:20px;overflow-wrap:anywhere}
.dfg-task-meta{display:flex;align-items:center;flex-wrap:wrap;column-gap:5px;font-size:11px;line-height:17px;color:var(--dsw-alias-label-secondary)}
.dfg-task-meta>:not(:first-child)::before{content:'·';margin-right:5px}
.dfg-task-status-done .dfg-task-title{color:var(--dsw-alias-label-secondary)}
.dfg-state-done{color:var(--dsw-alias-state-success-primary,#16864a)}
.dfg-state-doing{color:var(--dsw-alias-state-business-primary,#4387d9)}
.dfg-state-pending{color:var(--dsw-alias-label-secondary)}
.dfg-state-blocked{color:var(--dsw-alias-state-error-primary,#c64242)}
.dfg-task-expanded{display:flex;flex-direction:column;gap:10px;padding:10px 0 8px;margin-left:24px;min-width:0}
.dfg-task-note{color:var(--dsw-alias-label-secondary);white-space:pre-wrap;overflow-wrap:anywhere}
.dfg-ledger .dfg-task-more{width:auto;max-width:130px;padding:3px 6px;height:28px}
.dfg-plan-progress{display:flex;flex-direction:column;gap:5px;padding:0 5px 1px}
.dfg-plan-progress>div{display:flex;justify-content:space-between;gap:8px;color:var(--dsw-alias-label-secondary);font-size:11px;line-height:17px}
.dfg-plan-progress progress{appearance:none;width:100%;height:4px;border:0;border-radius:2px;overflow:hidden;background:var(--dsw-alias-border-l2);accent-color:var(--dsw-alias-state-success-primary,#16864a)}
.dfg-plan-progress progress::-webkit-progress-bar{background:var(--dsw-alias-border-l2)}
.dfg-plan-progress progress::-webkit-progress-value{background:var(--dsw-alias-state-success-primary,#16864a)}
.dfg-plan-progress progress::-moz-progress-bar{background:var(--dsw-alias-state-success-primary,#16864a)}
.dfg-plan-tools{margin-top:10px;font-size:12px}
.dfg-op-running{color:var(--dsw-alias-state-business-primary,var(--dsw-alias-label-primary))}
.dfg-op-committed,.dfg-op-completed{color:var(--dsw-alias-label-secondary)}
.dfg-op-unknown,.dfg-op-rejected{color:var(--dsw-alias-state-error-primary,#b52c3b)}
.dfg-task-form{display:flex;flex-direction:column;gap:14px;padding:14px;background:var(--dsw-alias-bg-layer-2);border-radius:var(--radius-sm,4px);min-width:0}
.dfg-task-form>label,.dfg-task-form fieldset{color:var(--dsw-alias-label-primary)}
.dfg-dependencies{border:0;padding:0;margin:0;display:flex;flex-direction:column;gap:8px;min-width:0}
.dfg-dependencies legend{padding:0;margin-bottom:8px;font-weight:500}
.dfg-dependencies .dfg-inline{overflow-wrap:anywhere}
.dfg-consequence{padding:10px;border:1px solid var(--dsw-alias-border-l2);color:var(--dsw-alias-label-primary);border-radius:var(--radius-sm,4px)}
.dfg-record-fields{display:grid;grid-template-columns:max-content minmax(0,1fr);gap:8px 16px;margin:0}
.dfg-record-fields dt{color:var(--dsw-alias-label-secondary)}
.dfg-record-fields dd{margin:0;overflow-wrap:anywhere;white-space:pre-wrap}
.dfg-new-task[open]{display:flex;flex-direction:column;gap:12px;padding-block:8px}
.dfg-operations{display:flex;flex-direction:column;gap:16px;min-width:0}
.dfg-operation-search{display:flex;align-items:flex-end;gap:8px;flex-wrap:wrap}
.dfg-operation-search>label{flex:1 1 160px}
.dfg-operation-list{display:flex;flex-direction:column;min-width:0}
.dfg-operation-row{display:grid;grid-template-columns:minmax(0,1fr) auto;gap:5px 12px;padding:12px 8px;border:0;border-bottom:1px solid var(--dsw-alias-border-l2);text-align:left;background:transparent;color:var(--dsw-alias-label-primary);cursor:pointer;min-width:0}
.dfg-operation-row:hover,.dfg-operation-row[aria-current=true]{background:var(--dsw-alias-interactive-bg-hover)}
.dfg-operation-name{display:flex;gap:12px;align-items:baseline;grid-column:1/-1}
.dfg-op-state{font-size:11px;white-space:nowrap}
.dfg-operation-id{overflow-wrap:anywhere;min-width:0;color:var(--dsw-alias-label-secondary)}
.dfg-operation-row time{font-size:11px;color:var(--dsw-alias-label-secondary)}
.dfg-operation-detail{display:flex;flex-direction:column;gap:14px;border-top:1px solid var(--dsw-alias-border-l2);padding-top:16px;min-width:0}
.dfg-operation-detail details[open]{display:flex;flex-direction:column;gap:8px}
.dfg-cancel-confirm{display:flex;flex-direction:column;gap:10px}
.dfg-empty{padding-block:24px;text-align:center;color:var(--dsw-alias-label-secondary)}
@container (max-width:440px){.dfg-task-form{padding:12px}.dfg-operation-row{grid-template-columns:minmax(0,1fr)}.dfg-operation-row time{grid-column:1}.dfg-operation-search{gap:6px}.dfg-operation-search>label{flex-basis:100%}}
.dfg-section-title{font-weight:600;padding-top:8px}
.dfg-ledger .dfg-inline{display:flex;flex-direction:row;align-items:center;gap:8px}
.dfg-ledger summary{cursor:pointer;color:var(--dsw-alias-label-secondary);padding-block:4px}
.dfg-ledger p{margin:0}
.dfg-ledger ul{margin:0;padding-left:20px}
.dfg-break{overflow-wrap:anywhere;max-width:75ch}
.dfg-node{gap:8px;border-top:1px solid var(--dsw-alias-border-l2);padding-top:12px}
.dfg-add{background:color-mix(in srgb,var(--dsw-alias-label-primary) 8%,transparent)}
.dfg-del{text-decoration:line-through}
.dfg-scope{display:flex;align-items:center;justify-content:space-between;gap:8px;font-size:12px;color:var(--dsw-alias-label-secondary)}
.dfg-snapshot,.dfg-snapshot-side{display:flex;flex-direction:column;gap:8px;min-width:0}
.dfg-snapshot-columns{display:grid;grid-template-columns:repeat(2,minmax(0,1fr));gap:12px}
.dfg-snapshot-side .dfg-diff{min-height:160px;max-height:480px}
.dfg-diff.dfg-wrap{white-space:pre-wrap;overflow-wrap:anywhere}
@container (max-width:440px){.dfg-snapshot-columns{grid-template-columns:minmax(0,1fr)}}
@container (max-width:260px){.dfg-filters{grid-template-columns:minmax(0,1fr)}.dfg-node-head{align-items:flex-start;flex-direction:column}.dfg-actions>button{flex-grow:1}}

/* ---------- 视觉语言：语义色与结构性装饰 ---------- */
/* 绿/橙/红/紫与参考实现同一组，明暗背景下均可读；本体沿用宿主字体与间距。 */
.dfg-ledger{--dfg-ok:#4caf7d;--dfg-warn:#e0a84a;--dfg-danger:#e57373;--dfg-info:#b388ff;--dfg-accent:var(--dsw-alias-button-primary-fill,#4a90e2);--dfg-hover:var(--dsw-alias-interactive-bg-hover,#8882);--dfg-surface:var(--dsw-alias-bg-layer-2,#8881)}

.dfg-ledger-overview{display:flex;align-items:center;flex-wrap:wrap;gap:5px;font-size:11px;line-height:18px;color:var(--dsw-alias-label-secondary)}
.dfg-last-activity{margin-left:auto}
.dfg-history-search{display:flex;flex-direction:column;gap:6px}
.dfg-search-line{display:flex;gap:6px;align-items:center}
.dfg-search-field{display:flex;align-items:center;gap:6px;flex:1;min-width:0;width:0;height:30px;padding:0 8px;border:0;border-radius:8px;background:var(--dsw-alias-bg-layer-2);color:var(--dsw-alias-label-secondary)}
.dfg-search-field input{min-width:0;flex:1;width:100%;height:30px;padding:0;border:0;border-radius:0;background:transparent;font:inherit;font-size:12px;box-shadow:none}
.dfg-history-search .dfg-filters{gap:6px}
.dfg-history-search .dfg-filters select,.dfg-history-search .dfg-filters input:not([type=checkbox]){height:30px;font-size:12px;background:var(--dsw-alias-bg-layer-2);border:0;border-radius:8px}
.dfg-path-filter{grid-column:1/-1;height:30px;border:0;background:var(--dsw-alias-bg-layer-2)}
.dfg-filter-buttons{display:flex;align-items:center;gap:4px;margin-left:auto}
.dfg-history-search .dfg-filters .dfg-actions{font-size:11px}
.dfg-timeline{display:flex;flex-direction:column;gap:12px;min-width:0;padding:0 3px}
.dfg-timeline .dfg-batch{display:flex;flex-direction:column;gap:3px;border:0;padding:0;background:transparent;border-radius:0;text-align:left;min-width:0}
.dfg-ledger .dfg-batch-title{display:grid;grid-template-columns:16px minmax(0,1fr) 14px;align-items:start;gap:8px;width:100%;height:auto;min-height:22px;padding:0;border:0;background:transparent;text-align:left;white-space:normal;font-size:13px;line-height:20px;font-weight:400}
.dfg-batch-title>span{min-width:0;overflow-wrap:anywhere}
.dfg-batch-title>.dfg-glyph{margin-top:2px}
.dfg-batch-title>.dfg-glyph:last-child{color:var(--dsw-alias-label-secondary);width:13px}
.dfg-batch-title:hover>span{text-decoration:underline;text-underline-offset:3px}
.dfg-batch-meta{display:flex;align-items:center;flex-wrap:wrap;gap:4px 8px;margin-left:24px;color:var(--dsw-alias-label-secondary);font-size:11px;line-height:17px}
.dfg-batch-paths{margin-left:24px;color:var(--dsw-alias-label-secondary);font-size:11px;line-height:17px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.dfg-batch-verification{margin-left:24px;font-size:11px;color:var(--dsw-alias-label-secondary)}
.dfg-glyph.dfg-kind-create{color:var(--dsw-alias-state-success-primary,#16864a)}
.dfg-glyph.dfg-kind-edit,.dfg-glyph.dfg-kind-rollback{color:var(--dsw-alias-state-warn-primary,#b97519)}
.dfg-glyph.dfg-kind-delete{color:var(--dsw-alias-state-error-primary,#c64242)}
.dfg-glyph.dfg-kind-external{color:var(--dsw-alias-state-business-primary,#4387d9)}
.dfg-ledger .dfg-back-link{height:auto;padding:0;justify-content:flex-start;font-size:12px;color:var(--dsw-alias-label-secondary)}

/* 胶囊徽标：只给状态与种类着色，不给装饰。 */
.dfg-badge.dfg-ok{color:var(--dfg-ok);border-color:color-mix(in srgb,var(--dfg-ok) 55%,transparent)}
.dfg-badge.dfg-warn{color:var(--dfg-warn);border-color:color-mix(in srgb,var(--dfg-warn) 55%,transparent)}
.dfg-badge.dfg-danger{color:var(--dfg-danger);border-color:color-mix(in srgb,var(--dfg-danger) 55%,transparent)}
.dfg-badge.dfg-info{color:var(--dfg-info);border-color:color-mix(in srgb,var(--dfg-info) 55%,transparent)}
.dfg-kind-dot{width:6px;height:6px;border-radius:50%;flex:0 0 auto;background:var(--dfg-accent)}
.dfg-kind-dot.rollback{background:var(--dfg-warn)}.dfg-kind-dot.external{background:var(--dfg-info)}.dfg-kind-dot.delete,.dfg-kind-dot.remove{background:var(--dfg-danger)}.dfg-kind-dot.create{background:var(--dfg-ok)}

.dfg-report-details{border:0;padding:0;margin-top:8px;font-size:12px}

`

/** Mount the stylesheet once; returns a disposer that removes it. */
export function mountStyles(): () => void {
  if (typeof document === 'undefined') return () => {}
  if (document.getElementById(STYLE_ID) !== null) return () => {}
  const element = document.createElement('style')
  element.id = STYLE_ID
  element.textContent = CSS
  document.head.appendChild(element)
  return () => {
    element.remove()
  }
}
