import React, { useEffect, useMemo, useRef, useState } from 'react'
import { Button, Input } from '@deepseek-ai/dsh-client-ui-primitives'
import { jsonRequest } from './http'
import { buildChangeTree, flattenVisible } from './change-tree'
import { Glyph } from './workbench-ui'
import { InfoTip } from './info-tip'
import { VirtualRows } from './virtual-rows'
import { parsePatch, splitRows, readReviewResponse, type PatchRow, type SplitRow } from './git-view-model'
import type { GitReview, GitScope } from '../shared/contracts.ts'

interface Entry { path: string; origPath: string | null; status: string; kind?: string; added: number | null; removed: number | null; binary: boolean }
interface Repo {
  isRepo: boolean; toplevel?: string; prefix?: string
  branch?: { head: string | null; oid?: string; upstream: string | null; ahead: number; behind: number; detached: boolean; initial: boolean }
  staged?: Entry[]; changes?: Entry[]; conflicts?: Entry[]; total?: number
}
interface Selection { scope: GitScope; entry: Entry }
interface FileRow { kind: 'group' | 'dir' | 'file'; key: string; name: string; depth: number; count?: number; scope: GitScope; entry?: Entry }
const GROUPS = [['conflict', '冲突', 'conflicts'], ['staged', '已暂存', 'staged'], ['worktree', '更改', 'changes']] as const
const scopeName = (scope: GitScope) => scope === 'staged' ? '已暂存' : scope === 'conflict' ? '冲突' : '工作区'
const selectionKey = (selection: Selection) => `${selection.scope}:${selection.entry.path}`
const fileName = (file: string) => file.slice(file.lastIndexOf('/') + 1)

function Counts({ added, removed }: { added: number | null; removed: number | null }) {
  return <span className="dfg-git-counts">{added !== null && added > 0 ? <span className="dfg-git-add">+{added}</span> : null}{removed !== null && removed > 0 ? <span className="dfg-git-del">−{removed}</span> : null}</span>
}

/** Highlight visible short lines only. Long lines remain complete plain text. */
const CODE_FILE_RE = /\.(?:[cm]?[jt]sx?|rs|py|go|java|c|cpp|h|css|json|ya?ml|sh)$/
const HASH_COMMENT_FILE_RE = /\.(?:py|ya?ml|sh)$/
const TOKEN_SLASH_RE = /("(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|\/\/.*$|\b(?:const|let|var|function|return|if|else|class|export|import|from|async|await|def|fn|pub|use|impl|struct|type|interface|true|false|null|None|self|new|throw|try|catch)\b|\b\d+(?:\.\d+)?\b)/g
const TOKEN_HASH_RE = /("(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|#(?![0-9a-fA-F]{3,8}(?:\b|$))[^\n]*$|\b(?:const|let|var|function|return|if|else|class|export|import|from|async|await|def|fn|pub|use|impl|struct|type|interface|true|false|null|None|self|new|throw|try|catch)\b|\b\d+(?:\.\d+)?\b)/g

const Code = React.memo(function Code({ text, file }: { text: string; file: string }) {
  if (text.length > 2000 || !CODE_FILE_RE.test(file)) return <>{text || ' '}</>
  const tokens = text.split(HASH_COMMENT_FILE_RE.test(file) ? TOKEN_HASH_RE : TOKEN_SLASH_RE)
  return <>{tokens.map((part, index) => {
    if (index % 2 === 0) return <span key={index}>{part}</span>
    const className = /^["']/.test(part)
      ? 'dfg-token-string'
      : /^(\/\/|#)/.test(part)
        ? 'dfg-token-comment'
        : /^\d/.test(part)
          ? 'dfg-token-number'
          : 'dfg-token-keyword'
    return <span key={index} className={className}>{part}</span>
  })}</>
})
function DiffCell({ row, file, side }: { row?: PatchRow; file: string; side?: 'old' | 'new' }) {
  return <div className="dfg-git-codecell" data-kind={row?.kind} role="cell">
    {side !== 'new' ? <span className="dfg-git-lineno">{row?.oldNo ?? ''}</span> : null}
    {side !== 'old' ? <span className="dfg-git-lineno">{row?.newNo ?? ''}</span> : null}
    <span className="dfg-git-sign" aria-hidden="true">{row?.kind === 'add' ? '+' : row?.kind === 'del' ? '−' : ' '}</span>
    <code>{row ? <Code text={row.text} file={file}/> : ' '}</code>
  </div>
}
function DiffView({ review, split }: { review: GitReview; split: boolean }) {
  const parsed = useMemo(() => parsePatch(review.patch), [review.patch])
  const paired = useMemo(() => split ? splitRows(parsed.rows) : [], [parsed.rows, split])
  const renderHeader = (text: string) => <div className="dfg-git-hunk" role="cell" title={text}>{text}</div>
  return <>
    {parsed.metadata.length ? <details className="dfg-git-metadata" open={!parsed.rows.length}><summary>{parsed.metadata.some(x => x.startsWith('Binary')) ? '二进制文件' : '文件属性'}</summary><pre>{parsed.metadata.join('\n')}</pre></details> : null}
    {!review.patch ? <p className="dfg-empty">没有差异</p> : parsed.rows.length ? <>
      <div className="dfg-git-diff-labels"><span>{review.scope === 'staged' ? 'HEAD → 暂存区' : review.scope === 'conflict' ? 'HEAD → 冲突工作区' : '暂存区 → 工作区'}</span><Counts added={parsed.added} removed={parsed.removed}/></div>
      {split ? <VirtualRows<SplitRow> rows={paired} rowHeight={22} label="并排差异" table className="dfg-git-code dfg-git-code-split" resetKey={`${review.identity}:split`}
        render={row => row.kind === 'hunk' || row.kind === 'note' ? renderHeader(row.text ?? '') : <><DiffCell row={row.left} file={review.path} side="old"/><DiffCell row={row.right} file={review.path} side="new"/></>}/>
        : <VirtualRows<PatchRow> rows={parsed.rows} rowHeight={22} label="统一差异" table className="dfg-git-code" resetKey={`${review.identity}:unified`}
          render={row => row.kind === 'hunk' || row.kind === 'note' ? renderHeader(row.text) : <DiffCell row={row} file={review.path}/>}/>}
    </> : null}
  </>
}

/** Local review stays in this page. Repository mutations belong to the host Git tab. */
export function GitPanel({ workspace, sessionId, active, openGitTab }: { workspace: string; sessionId: string; active: boolean; openGitTab?: () => boolean }) {
  const [state, setState] = useState<{ workspace: string; repo: Repo } | null>(null)
  const [busy, setBusy] = useState(false), [error, setError] = useState(''), [refresh, setRefresh] = useState(0)
  const [selection, setSelection] = useState<Selection | null>(null), [generation, setGeneration] = useState(0)
  const [search, setSearch] = useState(''), [filter, setFilter] = useState(''), [tree, setTree] = useState(true)
  const [collapsed, setCollapsed] = useState<Set<string>>(() => new Set())
  const [review, setReview] = useState<{ key: string; value: GitReview } | null>(null)
  const [diffBusy, setDiffBusy] = useState(false), [diffError, setDiffError] = useState('')
  const [context, setContext] = useState<'changes' | 'all'>('changes'), [split, setSplit] = useState(false)
  const [retry, setRetry] = useState(0), [hostError, setHostError] = useState('')
  const cache = useRef(new Map<string, GitReview>()), readingStatus = useRef(false)
  const repo = state?.workspace === workspace ? state.repo : null
  const selectedKey = selection ? selectionKey(selection) : ''
  useEffect(() => { const timer = setTimeout(() => setFilter(search.trim().toLowerCase()), 120); return () => clearTimeout(timer) }, [search])
  useEffect(() => { setSelection(null); setReview(null); setSearch(''); setFilter(''); setCollapsed(new Set()); setHostError(''); cache.current.clear() }, [workspace, sessionId])
  useEffect(() => {
    if (!active || !workspace || !sessionId) return
    const controller = new AbortController()
    readingStatus.current = true; setBusy(true); setError('')
    void jsonRequest<{ repo: Repo }>('/forge-git', new URLSearchParams({ sessionId, workspace }).toString(), undefined, controller.signal)
      .then(({ repo: next }) => {
        if (controller.signal.aborted) return
        cache.current.clear(); setState({ workspace, repo: next }); setGeneration(x => x + 1)
        setSelection(old => {
          if (!old) return null
          const entries = old.scope === 'staged' ? next.staged : old.scope === 'conflict' ? next.conflicts : next.changes
          const entry = entries?.find(entry => entry.path === old.entry.path)
          return entry ? { scope: old.scope, entry } : null
        })
      })
      .catch(e => { if (!controller.signal.aborted) setError(String(e.message ?? e)) })
      .finally(() => { if (!controller.signal.aborted) { readingStatus.current = false; setBusy(false) } })
    return () => { controller.abort(); readingStatus.current = false }
  }, [workspace, sessionId, active, refresh])
  useEffect(() => {
    if (!active || !sessionId || !selection || !repo || busy || readingStatus.current) return
    const controller = new AbortController(), key = `${generation}:${selectedKey}:${context}`
    setDiffError('')
    const hit = cache.current.get(key)
    if (hit) { cache.current.delete(key); cache.current.set(key, hit); setReview({ key, value: hit }); setDiffBusy(false); return }
    setDiffBusy(true)
    const params = new URLSearchParams({ sessionId, workspace, file: selection.entry.path, view: 'review', scope: selection.scope, context })
    if (selection.entry.origPath) params.set('original', selection.entry.origPath)
    if (selection.entry.kind === 'untracked' || (selection.scope === 'worktree' && selection.entry.status === 'U')) params.set('untracked', 'true')
    void jsonRequest<unknown>('/forge-git', params.toString(), undefined, controller.signal)
      .then(payload => {
        if (controller.signal.aborted) return
        const value = readReviewResponse(payload, { path: selection.entry.path, scope: selection.scope, context })
        cache.current.set(key, value)
        let size = [...cache.current.values()].reduce((sum, item) => sum + item.patch.length, 0)
        while (cache.current.size > 6 || size > 2_000_000) {
          const oldest = cache.current.keys().next().value!
          size -= cache.current.get(oldest)!.patch.length; cache.current.delete(oldest)
        }
        setReview({ key, value })
      })
      .catch(e => { if (!controller.signal.aborted) { cache.current.delete(key); setDiffError(String(e.message ?? e)) } })
      .finally(() => { if (!controller.signal.aborted) setDiffBusy(false) })
    return () => controller.abort()
  }, [workspace, sessionId, active, selectedKey, context, generation, busy, retry])
  const groups = useMemo(() => GROUPS.map(([scope, name, field]) => {
    const all = repo?.[field] ?? [], entries = filter ? all.filter(e => `${e.path}\n${e.origPath ?? ''}`.toLowerCase().includes(filter)) : all
    return { scope, name, entries, byPath: new Map(entries.map(entry => [entry.path, entry])), tree: tree ? buildChangeTree(entries) : [] }
  }), [repo, filter, tree])
  const rows = useMemo(() => {
    const result: FileRow[] = []
    for (const { scope, name, entries, byPath, tree: nodes } of groups) {
      if (!entries.length) continue
      result.push({ kind: 'group', key: scope, name, count: entries.length, depth: 0, scope })
      if (collapsed.has(scope)) continue
      if (!tree) { for (const entry of entries) result.push({ kind: 'file', key: `${scope}:${entry.path}`, name: fileName(entry.path), depth: 0, scope, entry }); continue }
      for (const { node, depth } of flattenVisible(nodes, path => !collapsed.has(`${scope}:dir:${path}`))) {
        result.push(node.kind === 'dir' ? { kind: 'dir', key: `${scope}:dir:${node.path}`, name: node.name, count: node.changes, depth, scope }
          : { kind: 'file', key: `${scope}:${node.path}`, name: node.name, depth: depth + 1, scope, entry: byPath.get(node.path)! })
      }
    }
    return result
  }, [groups, tree, collapsed])
  const toggle = (key: string) => setCollapsed(old => { const next = new Set(old); if (next.has(key)) next.delete(key); else next.add(key); return next })
  const openFile = (row: FileRow) => { setSelection({ scope: row.scope, entry: row.entry! }); setContext('changes'); setDiffError('') }
  const current = review?.key === `${generation}:${selectedKey}:${context}` ? review.value : null
  return <section className="dfg-git" aria-label="Git 变更浏览" aria-busy={busy}>
    <div className="dfg-git-head">
      <Glyph name="branch"/><span className="dfg-git-branch" title={repo?.toplevel}>{repo?.branch?.detached ? repo.branch.oid?.slice(0, 8) : repo?.branch?.head ?? 'Git'}</span>
      {repo?.branch?.upstream ? <span className="dfg-git-upstream" title={repo.branch.upstream}>↑{repo.branch.ahead} ↓{repo.branch.behind}</span> : null}
      <span className="dfg-git-head-spacer"/>
      {openGitTab ? <Button className="dfg-git-host" onClick={() => setHostError(openGitTab() ? '' : '宿主 Git 不可用，请在侧栏设置中启用。')}>打开宿主 Git <Glyph name="external"/></Button> : null}
      <Button className="dfg-icon-button" aria-label="刷新 Git" title="刷新 Git" disabled={busy || !workspace} onClick={() => setRefresh(x => x + 1)}><Glyph name="refresh"/></Button>
    </div>
    {hostError ? <p role="alert" className="dfg-error">{hostError}</p> : null}
    {error ? <p role="alert" className="dfg-error">{error}</p> : null}
    {!workspace ? <p className="dfg-empty">请选择工作区</p> : !repo ? <p role="status" className="dfg-empty">{busy ? '正在读取 Git…' : '尚未读取 Git'}</p> : !repo.isRepo ? <p className="dfg-empty">此工作区不在 Git 仓库内</p> : <>
      <div className="dfg-git-toolbar"><Input aria-label="筛选 Git 文件" placeholder="筛选文件" value={search} onChange={e => setSearch(e.target.value)} icon={<Glyph name="search"/>}/>
        <Button className="dfg-icon-button" aria-label={tree ? '切换列表视图' : '切换目录视图'} title={tree ? '列表视图' : '目录视图'} onClick={() => setTree(x => !x)}><Glyph name={tree ? 'list' : 'folder'}/></Button>
      </div>
      <div className="dfg-git-browser" data-preview={selection ? 'true' : undefined}>
        <div className="dfg-git-files">
          {!rows.length ? <p className="dfg-empty">{filter ? '没有匹配文件' : '工作区干净'}</p> : <VirtualRows<FileRow> rows={rows} rowHeight={28} label="Git 改动文件" resetKey={`${workspace}:${filter}:${tree}`}
            render={row => row.kind !== 'file' ? <Button className={row.kind === 'group' ? 'dfg-git-group-head' : 'dfg-git-dirrow'} aria-label={`${collapsed.has(row.key) ? '展开' : '收起'}${row.kind === 'group' ? row.name : `目录 ${row.name}`}`} aria-expanded={!collapsed.has(row.key)} onClick={() => toggle(row.key)} style={{ paddingInlineStart: 4 + row.depth * 12 }}>
              <span className="dfg-chevron" data-open={!collapsed.has(row.key) ? 'true' : undefined} aria-hidden="true">›</span>{row.kind === 'dir' ? <Glyph name="folder"/> : null}<span className="dfg-git-dirname">{row.name}</span><span className="dfg-git-count-pill">{row.count}</span>
            </Button> : <Button className="dfg-git-row" data-selected={selectedKey === row.key ? 'true' : undefined} aria-pressed={selectedKey === row.key} title={row.entry!.path} aria-label={`查看${scopeName(row.scope)}差异 ${row.entry!.path}`} onClick={() => openFile(row)} style={{ paddingInlineStart: 4 + row.depth * 12 }}>
              <Glyph name="file"/><span className="dfg-git-name">{row.name}</span><span className="dfg-git-dir">{!tree ? row.entry!.path.slice(0, -row.name.length) : ''}</span>
              <Counts added={row.entry!.added} removed={row.entry!.removed}/><span className="dfg-git-letter" data-tone={row.scope === 'conflict' ? 'deleted' : row.entry!.status === 'D' ? 'deleted' : ['A', 'U'].includes(row.entry!.status) ? 'added' : row.entry!.status === 'R' ? 'renamed' : 'modified'}>{row.scope === 'conflict' ? '!' : row.entry!.status === 'U' ? '?' : row.entry!.status}</span>
            </Button>}/>}
        </div>
        {selection ? <section className="dfg-git-preview" aria-label={`${selection.entry.path} 的 Git 差异`}>
          <div className="dfg-git-preview-head"><span className="dfg-git-name" title={selection.entry.path}>{fileName(selection.entry.path)}</span><span className="dfg-git-scope">{scopeName(selection.scope)}</span>
            <Button className="dfg-icon-button" aria-label="关闭差异" title="关闭差异" onClick={() => { setSelection(null); setReview(null) }}><Glyph name="close"/></Button></div>
          <div className="dfg-git-preview-tools"><Button aria-pressed={split} onClick={() => setSplit(x => !x)}>{split ? '统一视图' : '并排视图'}</Button>
            <Button aria-pressed={context === 'all'} disabled={diffBusy} onClick={() => setContext(x => x === 'all' ? 'changes' : 'all')}>{context === 'all' ? '仅看变更' : '展开上下文'}</Button>
            <InfoTip label="差异范围">{`${scopeName(selection.scope)}差异。默认每处保留 3 行上下文；展开后读取完整上下文。刷新会重新读取仓库和差异。`}</InfoTip>
          </div>
          {diffBusy ? <p role="status" className="dfg-status">正在读取差异…</p> : null}
          {diffError ? <div className="dfg-actions"><p role="alert" className="dfg-error">{diffError}</p><Button onClick={() => setRetry(x => x + 1)}>重试</Button></div> : null}
          {current ? <DiffView review={current} split={split}/> : null}
        </section> : null}
      </div>
    </>}
  </section>
}
