import React, { useEffect, useRef, useState } from 'react';
import { Button, Input, SegmentedTabs } from '@deepseek-ai/dsh-client-ui-primitives';
import { jsonRequest } from './http';
import type { LedgerCheckRow, LedgerSymbolChange } from '../ledger-api';
import { SnapshotCompare } from './snapshot-compare';
import { InfoTip } from './info-tip';
import { Glyph, RelativeTime, LineCounts, type LineCounts as Counts } from './workbench-ui';
import { ProjectPanel } from './project-panel';
import { OperationsPanel } from './operations-panel';
import { GitPanel } from './git-panel';
function verificationLabel(row: LedgerCheckRow) {
    const kinds: Record<string,string> = { tests:'测试', process:'命令', function:'函数断言' };
    const statuses: Record<string,string> = { passed:row.kind === 'process' ? '执行成功' : '通过', failed:'失败', stale:'已失效', partial:'部分验证', not_run:'未运行', unavailable:'不可用' };
    const count = row.checks > 1 ? `${row.checks} 项中 · ` : '';
    const scope = row.dependencyScope;
    const coverage = scope ? `选中 ${scope.selected} 个文件，跟踪 ${scope.added} 个静态依赖${scope.unresolved ? `，${scope.unresolved} 项未解析` : ''}${scope.limited ? '，扫描不完整' : ''}`
        : `仅跟踪所选 ${row.files.length} 个文件，不含其他依赖`;
    const drift = row.drifted.length ? ` · 已变化 ${row.drifted[0]}${row.drifted.length > 1 ? ` 等 ${row.drifted.length} 项` : ''}` : '';
    return `${count}${kinds[row.kind] ?? '检查'}${statuses[row.effective] ?? row.effective} · ${coverage}${drift}`;
}
interface BatchRow {
    id: number;
    ts: number;
    kind: string;
    reason: string;
    actor: string;
    dsh?: {
        sessionId: string;
        agentId: string;
        agentName: string;
        parentAgentName?: string;
        teamId?: string;
        task?: { id: string; revision: number; subject: string; ownerId: string };
    };
    reverted?: number;
    files: {
        file: string;
        op: string;
        bytes: number;
    }[];
    check?: LedgerCheckRow;
    lineChanges?: Counts;
}
interface DetailNode {
    node: string;
    file: string;
    op: string;
    diff: string;
    binary: boolean;
    truncated: boolean;
    unreadable?: boolean;
    symbols?: LedgerSymbolChange[];
    symbolSkipped?: string;
}
interface DetailPayload {
    batch: BatchRow;
    nodes: DetailNode[];
    symbolStatus?: 'complete' | 'partial' | 'unavailable';
}
interface ListPayload {
    workspace: string;
    batches: BatchRow[];
    total: number;
    signers?: Signer[];
    nextCursor?: string | null;
    summary?: { changes: number; files: number; lastActivity: number; lineChanges: Counts };
    actors?: string[];
}
interface Signer {
    sessionId: string;
    agentId: string;
    agentName: string;
    parentAgentName?: string;
}
interface Filters {
    keyword: string;
    pathContains: string;
    actor: string;
    kind: string;
    teamId: string;
    teamTaskId: string;
    agentName: string;
    parentAgentName: string;
}
interface Selection {
    batch?: number;
    throughBatch?: number;
    node?: string;
    pathContains?: string;
    version?: 'before' | 'after';
}
interface Preview {
    token: string;
    expiresAt: string;
    preview: {
        status: string;
        items: {
            file: string;
            action: string;
            detail: string;
        }[];
        note?: string;
    };
}
export interface LedgerTabProps {
    scope: {
        sessionId: string;
        cwd?: string;
    };
    visible?: boolean;
    /** Activates better-sidebar's own Git tab; false when it could not be opened. */
    openGitTab?: () => boolean;
}
const emptyFilters: Filters = {
    keyword: '', pathContains: '', actor: '', kind: '', teamId: '', teamTaskId: '', agentName: '', parentAgentName: ''
};
const message = (e: unknown) => e instanceof Error ? e.message : String(e);
function stamp(ts: number) { return new Date(ts).toLocaleString(); }
function DiffLine({ line }: {
    line: string;
}) { return <div className={line.startsWith('+') ? 'dfg-add' : line.startsWith('-') ? 'dfg-del' : line.startsWith('@@') ? 'dfg-hunk' : undefined}>{line || ' '}</div>; }
function ExportReport({ workspace, sessionId, batch }: { workspace: string; sessionId: string; batch?: number }) {
    const active = useRef<AbortController | null>(null);
    const [busy, setBusy] = useState(false);
    const [status, setStatus] = useState('');
    useEffect(() => () => active.current?.abort(), [workspace, sessionId, batch]);
    async function download() {
        if (active.current) return;
        const controller = new AbortController();
        active.current = controller;
        setStatus('');
        setBusy(true);
        try {
            const query = new URLSearchParams({ workspace, sessionId, action: 'export', includePatch: '1' });
            if (batch !== undefined) {
                query.set('fromBatch', String(batch));
                query.set('toBatch', String(batch));
            }
            const data = await jsonRequest<{ markdown: string; complete: boolean; truncated: boolean }>('/forge-ledger', query.toString(), undefined, controller.signal);
            if (controller.signal.aborted) return;
            const url = URL.createObjectURL(new Blob([data.markdown], { type: 'text/markdown;charset=utf-8' }));
            try {
                const link = document.createElement('a');
                link.href = url;
                link.download = batch ? `forge-b${batch}.md` : 'forge-session.md';
                link.click();
            } finally {
                setTimeout(() => URL.revokeObjectURL(url), 1000);
            }
            setStatus(data.truncated ? '已导出部分报告，详见文件中的限额说明。' : data.complete ? '已导出报告。' : '已导出报告，部分文件无法分析。');
        } catch (error) {
            if (!controller.signal.aborted) setStatus(message(error));
        } finally {
            if (!controller.signal.aborted) setBusy(false);
            active.current = null;
        }
    }
    return <div className="dfg-actions">
        <Button type="button" disabled={busy || !workspace || !sessionId} onClick={download}>{busy ? '导出中…' : batch ? '导出批次报告' : '导出整个会话报告'}</Button>
        {status ? <span role="status" className="dfg-status">{status}</span> : null}
    </div>;
}

export function LedgerTab(props: LedgerTabProps): React.ReactElement {
    const cwd = props.scope.cwd ?? '';
    const sessionId = props.scope.sessionId;
    const workspace = cwd;
    const [view, setView] = useState<'plan' | 'timeline' | 'files' | 'operations' | 'git'>('timeline');
    const [projectId,selectProject]=useState('');
    const [advanced, setAdvanced] = useState(false);
    const [summary, setSummary] = useState<ListPayload['summary']>(), [actors, setActors] = useState<string[]>([]), [signers, setSigners] = useState<Signer[]>([]);
    const actorLabel = (id: string) => signers.find(signer => signer.sessionId === id)?.agentName ?? id;
    const scrollRoot = useRef<HTMLDivElement | null>(null);
    useEffect(() => { scrollRoot.current?.scrollTo({ top: 0 }); }, [view, workspace]);
    const [snapshotNode, setSnapshotNode] = useState<string | null>(null);
    const [draft, setDraft] = useState<Filters>({
        ...emptyFilters
    }), [filters, setFilters] = useState<Filters>({
        ...emptyFilters
    });
    const [cursor, setCursor] = useState(''), [previous, setPrevious] = useState<string[]>([]), [nextCursor, setNextCursor] = useState<string | null>(null), [refresh, setRefresh] = useState(0);
    const [rows, setRows] = useState<BatchRow[]>([]), [total, setTotal] = useState(0), [listBusy, setListBusy] = useState(false), [error, setError] = useState('');
    const [openId, setOpenId] = useState<number | null>(null), [detail, setDetail] = useState<DetailPayload | null>(null), [detailBusy, setDetailBusy] = useState(false), [detailError, setDetailError] = useState('');
    const [selection, setSelection] = useState<Selection | null>(null), [reason, setReason] = useState(''), [preview, setPreview] = useState<Preview | null>(null), [rollbackError, setRollbackError] = useState(''), [rollbackBusy, setRollbackBusy] = useState(false), [result, setResult] = useState(''), [expired, setExpired] = useState(false);
    const listSequence = useRef(0), detailSequence = useRef(0), rollbackSequence = useRef(0), rollbackController = useRef<AbortController | null>(null), rollbackLock = useRef(false);
    useEffect(() => { selectProject(''); setView('timeline'); setOpenId(null); setSelection(null); setPreview(null); }, [sessionId, cwd]);
    useEffect(() => { setOpenId(null); setDetail(null); setSelection(null); setPreview(null); setRollbackError(''); setDetailError(''); setResult(''); setRows([]); setTotal(0); setSummary(undefined); setActors([]); setSigners([]); setCursor(''); setPrevious([]); setNextCursor(null); rollbackSequence.current++; rollbackController.current?.abort(); rollbackLock.current = false; setRollbackBusy(false); }, [workspace, sessionId]);
    useEffect(() => {
        if (props.visible === false)
            return;
        const controller = new AbortController(), sequence = ++listSequence.current;
        if (!workspace || !sessionId) {
            setRows([]);
            setTotal(0);
            setListBusy(false);
            return;
        }
        setListBusy(true);
        setError('');
        const query = new URLSearchParams({
            sessionId, workspace, limit: '50', ...Object.fromEntries(Object.entries(filters).filter(([, v]) => v)),
        });
        if (cursor)
            query.set('cursor', cursor);
        void jsonRequest<ListPayload>('/forge-ledger', query.toString(), undefined, controller.signal).then(payload => {
            if (!controller.signal.aborted && sequence === listSequence.current) {
                setRows(payload.batches);
                setTotal(payload.total);
                setSummary(payload.summary); setActors(payload.actors ?? []);
                setSigners(payload.signers ?? []);
                setNextCursor(payload.nextCursor ?? null);
            }
        }).catch(e => {
            if (!controller.signal.aborted && sequence === listSequence.current)
                setError(message(e));
        }).finally(() => {
            if (!controller.signal.aborted && sequence === listSequence.current)
                setListBusy(false);
        });
        return () => controller.abort();
    }, [workspace, sessionId, filters, cursor, refresh, props.visible]);
    useEffect(() => {
        const controller = new AbortController(), sequence = ++detailSequence.current;
        setDetail(null);
        setSnapshotNode(null);
        setDetailError('');
        setDetailBusy(false);
        if (openId === null || !workspace || !sessionId)
            return;
        setDetailBusy(true);
        void jsonRequest<DetailPayload>('/forge-ledger', new URLSearchParams({
            sessionId, workspace, batch: String(openId), symbols: '1'
        }).toString(), undefined, controller.signal).then(payload => {
            if (!controller.signal.aborted && sequence === detailSequence.current)
                setDetail(payload);
        }).catch(e => {
            if (!controller.signal.aborted && sequence === detailSequence.current)
                setDetailError(message(e));
        }).finally(() => {
            if (!controller.signal.aborted && sequence === detailSequence.current)
                setDetailBusy(false);
        });
        return () => controller.abort();
    }, [workspace, sessionId, openId, refresh]);
    useEffect(() => {
        setExpired(false);
        if (!preview)
            return;
        const remaining = Date.parse(preview.expiresAt) - Date.now();
        if (!Number.isFinite(remaining) || remaining <= 0) {
            setExpired(true);
            return;
        }
        const timer = setTimeout(() => setExpired(true), Math.min(remaining, 2147483647));
        return () => clearTimeout(timer);
    }, [preview]);
    useEffect(() => () => { rollbackSequence.current++; rollbackController.current?.abort(); }, []);
    useEffect(() => {
        if (JSON.stringify(draft) === JSON.stringify(filters)) return;
        const timer = setTimeout(() => { resetPage(); setFilters({ ...draft }); }, 300);
        return () => clearTimeout(timer);
    }, [draft, filters]);
    function resetPage() { setCursor(''); setPrevious([]); setNextCursor(null); }
    function changeView(value: string) { setView(value as typeof view); if (value === 'timeline') { setOpenId(null); setSelection(null); setPreview(null); } }
    function chooseRollback(value: Selection) { rollbackSequence.current++; rollbackController.current?.abort(); rollbackLock.current = false; setRollbackBusy(false); setSelection(value); setPreview(null); setRollbackError(''); setResult(''); }
    async function rollback(confirm: boolean) {
        if (!selection || !reason.trim() || rollbackLock.current || confirm && (!preview || expired))
            return;
        const controller = new AbortController();
        rollbackController.current?.abort();
        rollbackController.current = controller;
        const sequence = ++rollbackSequence.current;
        rollbackLock.current = true;
        setRollbackBusy(true);
        setRollbackError('');
        setResult('');
        if (!confirm)
            setPreview(null);
        try {
            const payload = await jsonRequest<any>('/forge-ledger', '', confirm ? {
                action: 'confirm', sessionId, workspace, token: preview!.token, reason
            } : {
                action: 'preview', sessionId, workspace, selection, reason
            }, controller.signal);
            if (controller.signal.aborted || sequence !== rollbackSequence.current)
                return;
            if (confirm) {
                setPreview(null);
                if (payload.result?.status === 'applied' && payload.result?.dryRun === false) {
                    setResult(`已应用回退 · 新批次 #${payload.result.newBatch}`);
                    resetPage();
                    setRefresh(v => v + 1);
                }
                else
                    setRollbackError('服务未返回已应用凭证；请刷新台账核查并重新预览。');
            }
            else
                setPreview(payload);
        }
        catch (e) {
            if (!controller.signal.aborted && sequence === rollbackSequence.current) {
                setPreview(null);
                setRollbackError(`${message(e)} · 请重新预览后再确认`);
            }
        }
        finally {
            if (sequence === rollbackSequence.current) {
                rollbackLock.current = false;
                setRollbackBusy(false);
            }
        }
    }
    const rollbackView = selection ? <section className="dfg-rollback" aria-label="回退预览与确认">
    <h3>回退{selection.node ? `节点 ${selection.node}${selection.version === 'after' ? ' · 完成后版本' : ' · 改动前版本'}` : selection.throughBatch !== undefined ? `至 #${selection.throughBatch}` : `批次 #${selection.batch}`}</h3>
    <p className="dfg-status">快照回退会覆盖文件的当前内容。先检查预览，再明确确认。</p>
    <label>必填理由<textarea aria-label="回退理由" value={reason} disabled={rollbackBusy} onChange={e => { setReason(e.target.value); setPreview(null); setRollbackError(''); }}/>
    </label>
    <div className="dfg-actions">
    <Button type="button" disabled={rollbackBusy || !reason.trim()} onClick={() => void rollback(false)}>预览回退</Button>
    <Button type="button" disabled={rollbackBusy || !preview || expired || !reason.trim()} onClick={() => void rollback(true)}>确认回退</Button>
    <Button type="button" disabled={rollbackBusy} onClick={() => { setSelection(null); setPreview(null); }}>取消回退</Button>
    </div>{rollbackBusy ? <p role="status">回退请求中…</p> : null}{preview ? <>
        <p className="dfg-status">预览有效至 {preview.expiresAt}{expired ? ' · 已过期，请重新预览' : ''}</p>
        <ul>{preview.preview.items?.map((item, i) => <li key={i} className="dfg-break">{item.action} · {item.file} · {item.detail}</li>)}</ul>{preview.preview.note ? <p>{preview.preview.note}</p> : null}</> : null}{rollbackError ? <p role="alert" className="dfg-error">{rollbackError}</p> : null}{result ? <p role="status">{result}</p> : null}</section> : null;
    const viewTabs = [
        { value: 'plan', label: '计划', id: 'forge-tab-plan', panelId: 'forge-panel-plan' },
        { value: 'timeline', label: '施工线', id: 'forge-tab-timeline', panelId: 'forge-panel-timeline' },
        { value: 'files', label: '文件', id: 'forge-tab-files', panelId: 'forge-panel-files' },
        { value: 'operations', label: '详情', id: 'forge-tab-operations', panelId: 'forge-panel-operations' },
        { value: 'git', label: 'Git', id: 'forge-tab-git', panelId: 'forge-panel-git' },
    ];
    const knownSignerIds = new Set(signers.map(signer => signer.sessionId));
    const signerOptions = [
        ...signers.map(signer => ({ value: signer.sessionId, label: signer.parentAgentName
            ? `子代理 ${signer.agentName} · 父代理 ${signer.parentAgentName}` : `父代理 ${signer.agentName}` })),
        ...actors.filter(actor => !knownSignerIds.has(actor)).map(actor => ({ value: actor, label: actor })),
    ];
    const authorLabel = (author: NonNullable<BatchRow['dsh']>) => author.parentAgentName
        ? `子代理 ${author.agentName} · 父代理 ${author.parentAgentName}` : `父代理 ${author.agentName}`;
    return <div className="dfg-ledger" data-view={view} ref={scrollRoot} role="region" aria-label="台账滚动区" tabIndex={0}>
    <SegmentedTabs items={viewTabs} value={view} onChange={changeView} label="台账视图" className="dfg-view-tabs"/>
    {!workspace ? <p className="dfg-status">当前会话没有可用工作区。</p> : null}
    <div className="dfg-current-panel" role="tabpanel" id={'forge-panel-'+view} aria-labelledby={'forge-tab-'+view}>
    {view==='plan'||view==='files' ? (workspace&&sessionId&&props.visible!==false ? <ProjectPanel key={JSON.stringify([workspace,sessionId,projectId,view])} workspace={workspace} sessionId={sessionId} projectId={projectId} select={selectProject} files={view==='files'} onBatch={id=>{setView('timeline');setOpenId(id)}}/>:null) : view === 'timeline' ? <>
    {openId !== null ? <>
        <div className="dfg-ledger-head">
        <Button type="button" className="dfg-link" onClick={() => { setOpenId(null); setView('timeline'); setSelection(null); setPreview(null); }}>← 返回台账</Button>
        <span>#{openId}</span>
        </div>{detailError ? <p role="alert" className="dfg-error">{detailError}</p> : null}{detailBusy ? <p role="status">读取详情中…</p> : null}{rollbackView}{detail ? <>
            <p className="dfg-break">{detail.batch.reason}</p>
            <ExportReport key={JSON.stringify([workspace,sessionId,openId])} workspace={workspace} sessionId={sessionId} batch={openId}/>
            <p className="dfg-status">{detail.batch.dsh ? authorLabel(detail.batch.dsh) : `署名 ${detail.batch.actor}`}{detail.batch.dsh?.task ? ` · Team task ${detail.batch.dsh.task.id} ${detail.batch.dsh.task.subject}` : ''} · {stamp(detail.batch.ts)}</p>
            <div className="dfg-actions">
            <Button type="button" onClick={() => chooseRollback({
                batch: openId
            })}>回退整个批次</Button>
            <Button type="button" onClick={() => chooseRollback({
                throughBatch: openId
            })}>恢复至此批次之后</Button>
            </div>
            {detail.symbolStatus === 'partial' ? <p className="dfg-status">符号摘要仅覆盖部分变更，请核对快照。</p>
                : detail.symbolStatus === 'unavailable' ? <p className="dfg-status">符号摘要暂不可用，可查看下方行级差异。</p> : null}
            {detail.nodes.map(node => <section key={node.node} className="dfg-node">
                <div className="dfg-node-head">
                <span className="dfg-node-file" title={node.file}>{node.file}</span>
                <span className="dfg-ledger-meta">{node.op}{node.truncated ? ' · 截断' : ''}</span>
                </div>
                {node.symbols?.length ? <ul aria-label="符号变更" className="dfg-symbol-changes">{node.symbols.map((s, index) =>
                    <li className="dfg-break" key={index}>
                        <span>{({ added: '新增', removed: '删除', modified: '修改' })[s.change]}</span>{' '}
                        <code>{s.qualifiedName}</code> · {s.kind}{s.ambiguousIdentity ? ' · 同名，按位置配对' : ''}
                    </li>)}</ul> : null}
                {node.symbolSkipped ? <p className="dfg-status">已跳过符号分析 · {node.symbolSkipped}</p> : null}
                <Button className="dfg-link" type="button" aria-label={`回退节点 ${node.node}`} onClick={() => chooseRollback({
                    batch: openId, node: node.node
                })}>预览回退此节点</Button>
                <div className="dfg-actions">
                    <Button type="button" aria-label={`恢复节点 ${node.node} 完成后版本`} onClick={() => chooseRollback({ batch: openId, node: node.node, version: 'after' })}>恢复完成后版本</Button>
                    <Button type="button" aria-label={`查看完整快照 ${node.node}`} onClick={() => setSnapshotNode(snapshotNode === node.node ? null : node.node)}>{snapshotNode === node.node ? '收起完整快照' : '查看完整快照'}</Button>
                </div>
                {snapshotNode === node.node ? <SnapshotCompare key={`${sessionId}:${workspace}:${node.node}`} sessionId={sessionId} workspace={workspace} node={node.node}/> : null}
                {node.unreadable ? <p className="dfg-error">{node.diff}</p> : node.binary ? <p>{node.diff}</p> : <pre className="dfg-diff">{node.diff.split('\n').map((line, i) => <DiffLine key={i} line={line}/>)}</pre>}</section>)}</> : null}</> : <>
      <div className="dfg-ledger-overview"><span>{total} 批{summary ? ` · ${summary.changes} 次改动 · ${summary.files} 个文件` : ''}</span><LineCounts value={summary?.lineChanges}/><span className="dfg-last-activity">{listBusy ? <span role="status">读取中…</span> : <RelativeTime value={summary?.lastActivity}/>}</span></div>
      <ExportReport key={JSON.stringify([workspace,sessionId])} workspace={workspace} sessionId={sessionId}/>
      <form aria-label="台账筛选"  className="dfg-history-search" onSubmit={e => { e.preventDefault(); resetPage(); setFilters({ ...draft }); setRefresh(v => v + 1); }}>
        <div className="dfg-search-line"><Input className="dfg-search-field" icon={<Glyph name="search"/>} type="search" aria-label="关键词" placeholder="搜索原因、路径" value={draft.keyword} onChange={e => setDraft(d => ({ ...d, keyword: e.target.value }))}/><Button type="button" className="dfg-icon-button" aria-label="展开筛选" title="筛选" aria-expanded={advanced} aria-controls="forge-history-filters" onClick={() => setAdvanced(value => !value)}><Glyph name="filter"/></Button></div>
        <div className="dfg-filters" id="forge-history-filters" hidden={!advanced}>
          <Input className="dfg-path-filter" aria-label="文件路径包含" placeholder="文件路径" value={draft.pathContains} onChange={e => setDraft(d => ({ ...d, pathContains: e.target.value }))}/>
          <Input aria-label="DSH Team ID" placeholder="DSH Team ID" value={draft.teamId} onChange={e => setDraft(d => ({ ...d, teamId: e.target.value }))}/>
          <Input aria-label="DSH Team task ID" placeholder="DSH Team task ID" value={draft.teamTaskId} onChange={e => setDraft(d => ({ ...d, teamTaskId: e.target.value }))}/>
          <Input aria-label="DSH Agent 名称" placeholder="DSH Agent 名称" value={draft.agentName} onChange={e => setDraft(d => ({ ...d, agentName: e.target.value }))}/>
          <Input aria-label="直接父 Agent 名称" placeholder="直接父 Agent 名称" value={draft.parentAgentName} onChange={e => setDraft(d => ({ ...d, parentAgentName: e.target.value }))}/>
          <select aria-label="实际署名" value={draft.actor} onChange={e => setDraft(d => ({ ...d, actor: e.target.value }))}><option value="">全部署名</option>{signerOptions.map(signer => <option key={signer.value} value={signer.value}>{signer.label}</option>)}{draft.actor && !signerOptions.some(signer => signer.value === draft.actor) ? <option value={draft.actor}>{actorLabel(draft.actor)}</option> : null}</select>
          <select aria-label="批次类型" value={draft.kind} onChange={e => setDraft(d => ({ ...d, kind: e.target.value }))}><option value="">全部操作</option><option value="edit">文件施工</option><option value="rollback">回退</option><option value="external">外部改动</option></select>
          <div className="dfg-actions dfg-filter-footer"><InfoTip label="施工归属说明">署名来自实际执行的 DSH Agent；同一会话中的子代理会单独标记。</InfoTip><span className="dfg-filter-buttons"><Button type="button" hidden={!Object.values(draft).some(Boolean)} onClick={() => { setDraft({ ...emptyFilters }); setFilters({ ...emptyFilters }); resetPage(); }}>清空筛选</Button><Button className="dfg-icon-button" aria-label="刷新" title="刷新" type="button" disabled={listBusy} onClick={() => { resetPage(); setRefresh(v => v + 1); }}><Glyph name="refresh"/></Button></span></div>
        </div>
        <button type="submit" aria-label="应用筛选" hidden>应用筛选</button>
      </form>
      {error ? <p role="alert" className="dfg-error">{error} <Button type="button" onClick={() => { resetPage(); setRefresh(v => v + 1); }}>从首页重试</Button></p> : null}
      {!listBusy && !error && rows.length === 0 ? <p className="dfg-empty">暂无匹配记录</p> : null}
      <div className="dfg-timeline" role="group" aria-label="施工时间线">
      {rows.map(row => {
        const type = row.kind === 'rollback' ? 'rollback' : row.kind === 'external' ? 'external' : row.files.length && row.files.every(f => f.op === 'create') ? 'create' : row.files.length && row.files.every(f => f.op === 'delete') ? 'delete' : row.kind;
        const typeLabel: Record<string, string> = { edit: '编辑', create: '新建', delete: '删除', rollback: '回退', external: '外部改动', project: '历史操作' };
        return <article key={row.id} className={`dfg-batch dfg-kind-${type}`}>
          <Button type="button" className="dfg-batch-title" aria-label={`查看批次 #${row.id}`} onClick={() => setOpenId(row.id)}><Glyph name={type === 'create' ? 'plus' : type === 'rollback' ? 'undo' : type === 'delete' ? 'blocked' : 'edit'} className={`dfg-kind-${type}`}/><span>{row.reason}</span><Glyph name="chevron"/></Button>
          <div className="dfg-batch-meta"><span>b{row.id}</span><span>{typeLabel[type] ?? type}</span><span title={row.actor}>{row.dsh ? authorLabel(row.dsh) : `署名 ${actorLabel(row.actor)}`}</span>{row.dsh?.task ? <span>Team task {row.dsh.task.id}</span> : null}<RelativeTime value={row.ts}/><LineCounts value={row.lineChanges}/>{row.reverted !== undefined ? <span>已回退 #{row.reverted}</span> : null}</div>
          <div className="dfg-batch-paths" title={row.files.map(f => f.file).join('\n')}>{row.files.map(f => f.file).join(' · ')}</div>
          {row.check ? <div className="dfg-batch-verification" title={[...row.check.drifted.map(file => '已变化 '+file),...row.check.files].join('\n')}>{verificationLabel(row.check)}</div> : null}
        </article>;
      })}

      </div>
      <nav aria-label="台账分页" className="dfg-actions" hidden={!nextCursor && previous.length === 0}>
        <Button type="button" disabled={listBusy || previous.length === 0} onClick={() => { setCursor(previous[previous.length - 1]); setPrevious(p => p.slice(0, -1)); }}>上一页</Button>
        <Button type="button" disabled={listBusy || !nextCursor} onClick={() => {
                if (nextCursor) {
                    setPrevious(p => [...p, cursor]);
                    setCursor(nextCursor);
                }
            }}>下一页</Button>
        </nav>
    </> }</> : view === 'operations' ? <><h3>操作记录</h3><OperationsPanel workspace={workspace} sessionId={sessionId} onBatch={batch => { setView('timeline'); setOpenId(batch); }}/></>
      : <GitPanel workspace={workspace} active={view === 'git'} openGitTab={props.openGitTab} />}
    </div>
  </div>;
}
