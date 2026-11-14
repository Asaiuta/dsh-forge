import React, { useEffect, useRef, useState } from 'react';
import { Button, Input, SegmentedTabs } from '@deepseek-ai/dsh-client-ui-primitives';
import { GitPanel } from './git-panel';
import { TaskPanel, type Task, type TaskSession } from './task-panel';
import { OperationsPanel } from './operations-panel';
import { InfoTip } from './info-tip';
import { Glyph, RelativeTime, LineCounts, type LineCounts as Counts } from './workbench-ui';
import { jsonRequest } from './project-http';
export { jsonRequest, endpoint } from './project-http';
export type ProjectView = 'plan' | 'timeline' | 'files' | 'detail' | 'git';
const views = [['plan', '计划'], ['timeline', '施工线'], ['files', '文件'], ['detail', '详情'], ['git', 'Git']].map(([value, label]) => ({ value, label, id: `forge-tab-${value}`, panelId: `forge-panel-${value}` }));
export interface ProjectNavigation { projectId: string; taskId?: string; file?: string; actor?: string; batch?: number; label?: string }
interface Evidence {
    version: number; projectRevision: number;
    batches: { id: number; nodes: { node: string; file: string; before: string | null; after: string | null }[] }[];
    verification: { id: string; recorded: string; effective: string; applicable: boolean; drifted: string[] }[];
}
interface Project {
    id: string;
    workspace: string;
    name: string;
    revision: number;
    status: string;
    createdAt?: number; updatedAt?: number;
    todoSource?: {sessionId: string; callId: string; capturedAt: number; turn?: number | null; callIds?: string[]; writes?: number; todos: {content: string; status: string}[]};
    tasks: Task[];
    links: {
        taskId: string;
        batchId: number;
    }[];
    reports: {
        id: string;
        status: string;
        conclusion: string;
        issues: string[];
        submittedBy?: string;
        evidence?: Evidence;
    }[];
}
interface Overview {
    batches: number;
    changes?: number; lastActivity?: number;
    actors: {
        actor: string;
        batches: number; lineChanges?: Counts;
    }[];
    files: {
        file: string;
        count: number; lineChanges?: Counts;
    }[];
    lineChanges: {
        added: number;
        deleted: number;
        unavailable: number;
        method: string;
    };
}
export function ProjectPanel({ workspace, onWorkspace, initialProjectId, onNavigate, view: controlledView, onView, hasDetail = false, visible = false, openGitTab, children, workspaceTools, workspaceBatches, onSessions }: {
    workspace: string;
    onWorkspace: (workspace: string, projectId?: string) => void;
    initialProjectId?: string;
    onNavigate?: (value: ProjectNavigation | null) => void;
    view?: ProjectView;
    hasDetail?: boolean;
    visible?: boolean;
    openGitTab?: () => boolean;
    onView?: (value: ProjectView) => void;
    children?: React.ReactNode;
    workspaceTools?: React.ReactNode;
    workspaceBatches?: number;
    onSessions?: (sessions: TaskSession[]) => void;
}) {
    const [localView, setLocalView] = useState<ProjectView>('plan'), [query, setQuery] = useState('');
    const [timelineMode, setTimelineMode] = useState<'changes' | 'operations'>('changes'), [operationId, setOperationId] = useState<string>();
    const [sessions, setSessions] = useState<TaskSession[]>([]);
    const lastRequest = useRef<{ key: string; id: string } | null>(null);
    const projectMenu = useRef<HTMLDetailsElement>(null);
    const view = controlledView ?? localView;
    function changeView(value: string) { setLocalView(value as ProjectView); onView?.(value as ProjectView); }
    function drill(value: ProjectNavigation) { setTimelineMode('changes'); changeView('timeline'); onNavigate?.(value); }
    function selectProject(p: Project | undefined) {
        setOperationId(undefined); lastRequest.current = null;
        setProject(p ?? null); changeView('plan');
        if (!p || p.workspace === workspace) onNavigate?.(p ? { projectId: p.id, label: p.name } : null);
        if (p && p.workspace !== workspace) onWorkspace(p.workspace, p.id);
    }
    const [projects, setProjects] = useState<Project[]>([]), [project, setProject] = useState<Project | null>(null), [overview, setOverview] = useState<Overview | null>(null);
    const [name, setName] = useState(''), [title, setTitle] = useState(''), [note, setNote] = useState(''), [batch, setBatch] = useState(''), [selected, setSelected] = useState<string[]>([]);
    const [conclusion, setConclusion] = useState(''), [issues, setIssues] = useState(''), [reportStatus, setReportStatus] = useState('draft');
    const [busy, setBusy] = useState(false), [error, setError] = useState(''), [all, setAll] = useState(false), [refresh, setRefresh] = useState(0);
    const [projectRefresh, setProjectRefresh] = useState(0);
    const epoch = useRef(0), mutation = useRef(false);
    useEffect(() => { epoch.current++; setProject(null); setOverview(null); setSelected([]); setSessions([]); setOperationId(undefined); setError(''); setBusy(false); mutation.current = false; lastRequest.current = null; }, [workspace]);
    // Sidebar tabs stay mounted: reload whenever the tab is shown again so a Todo written meanwhile appears without a manual refresh.
    useEffect(() => { if (visible) setRefresh(x => x + 1); }, [visible]);
    useEffect(() => {
        const controller = new AbortController();
        const generation = epoch.current;
        setBusy(true);
        void jsonRequest<any>('/forge-projects', all ? '' : new URLSearchParams({
            workspace
        }).toString(), undefined, controller.signal).then(p => {
            if (!controller.signal.aborted && generation === epoch.current) {
                setProjects(p.projects);
                if (initialProjectId)
                    setProject(p.projects.find((candidate: Project) => candidate.id === initialProjectId) ?? null);
            }
        }).catch(e => {
            if (!controller.signal.aborted)
                setError(String(e.message));
        }).finally(() => {
            if (!controller.signal.aborted && generation === epoch.current)
                setBusy(false);
        });
        return () => controller.abort();
    }, [workspace, all, refresh, initialProjectId]);
    useEffect(() => {
        setOverview(null);
        if (!project)
            return;
        const controller = new AbortController();
        void jsonRequest<any>('/forge-projects', new URLSearchParams({
            workspace: project.workspace, projectId: project.id
        }).toString(), undefined, controller.signal).then(p => {
            if (!controller.signal.aborted) {
                setOverview(p.overview);
                setProject(p.project);
                setSessions(p.sessions ?? []);
                onSessions?.(p.sessions ?? []);
            }
        }).catch(e => {
            if (!controller.signal.aborted)
                setError(e.message);
        });
        return () => controller.abort();
    }, [project?.id, project?.revision, workspace, projectRefresh]);
    async function mutate(action: string, fields: Record<string, unknown>, base: Project | null = project, taskForm = false): Promise<Project | null> {
        if (mutation.current)
            return null;
        mutation.current = true;
        setBusy(true);
        setError('');
        const generation = epoch.current;
        try {
            const input = {
                action, workspace: base?.workspace ?? workspace, ...(base ? {
                    projectId: base.id, revision: base.revision
                } : {}), ...fields
            };
            const key = JSON.stringify(input);
            if (lastRequest.current?.key !== key) lastRequest.current = { key, id: crypto.randomUUID() };
            const payload = await jsonRequest<{ project: Project }>('/forge-projects', '', { ...input, operationId: lastRequest.current.id });
            if (generation !== epoch.current)
                return null;
            setProject(payload.project);
            if (action === 'create') onNavigate?.({ projectId: payload.project.id, label: payload.project.name });
            setProjects(old => [payload.project, ...old.filter(p => p.id !== payload.project.id)]);
            setOperationId(undefined);
            lastRequest.current = null;
            return payload.project;
        }
        catch (e) {
            if (generation === epoch.current) {
                setOperationId(lastRequest.current?.id);
                if (taskForm) throw e;
                setError(e instanceof Error ? e.message : String(e));
            }
            return null;
        }
        finally {
            if (generation === epoch.current) {
                mutation.current = false;
                setBusy(false);
            }
        }
    }
    async function linkTasks() {
        if (!project)
            return;
        let current = project;
        for (const taskId of selected) {
            if (current.links.some(l => l.taskId === taskId && l.batchId === Number(batch)))
                continue;
            const next = await mutate('link', {
                taskId, batchId: Number(batch)
            }, current);
            if (!next)
                return;
            current = next;
        }
    }
    const todoPlans = projects.filter(p => p.todoSource).sort((a, b) => b.createdAt - a.createdAt);
    const activeTasks = project?.tasks.filter(t => !t.archived) ?? [];
    const completed = activeTasks.filter(t => t.status === 'done').length, doing = activeTasks.filter(t => t.status === 'doing').length;
    const percent = activeTasks.length ? Math.round(completed / activeTasks.length * 100) : 0;
    const tabCounts: Record<string, number | undefined> = { plan: project ? activeTasks.length : undefined, timeline: project ? overview?.batches : workspaceBatches, files: project ? overview?.files.length : undefined };
    const tabItems = views.map(item => ({ ...item, label: <>{item.label}{tabCounts[item.value] === undefined ? null : <span className="dfg-tab-count">{tabCounts[item.value]}</span>}</> }));
    const sessionLabel = (id: string) => sessions.find(s => s.id === id)?.label ?? id;
    return <section className="dfg-workbench" aria-label="工程管理">
    <aside className="dfg-project-index" aria-label="工程索引">
      <select className="dfg-project-picker" aria-label="选择工程" disabled={busy} value={project?.id ?? ''} onChange={e => selectProject(projects.find(p => p.id === e.target.value))}>
        <option value="">工作区全部施工</option>{projects.filter(p => p.id === project?.id || `${p.name} ${p.id}`.toLocaleLowerCase().includes(query.toLocaleLowerCase())).map(p => <option value={p.id} key={p.id}>{p.name}</option>)}
      </select>
      {project ? <span className={`dfg-project-status dfg-project-status-${project.status}`}>{{ active: '进行中', review: '待验收', accepted: '已验收', archived: '已归档' }[project.status] ?? project.status}</span> : null}
      <Button size="sm" type="button" className="dfg-icon-button" aria-label="刷新工程" title="刷新工程" disabled={busy} onClick={() => { setRefresh(x => x + 1); setProjectRefresh(x => x + 1); }}><Glyph name="refresh"/></Button>
      <details ref={projectMenu} className="dfg-project-tools"><summary aria-label="工程管理" title="工程管理"><Glyph name="more"/></summary>
        <div className="dfg-project-menu">
          <div className="dfg-actions"><Button size="sm" onClick={() => { if (projectMenu.current) projectMenu.current.open = false; changeView('timeline'); setTimelineMode('operations'); }}>操作记录</Button><Button size="sm" onClick={() => { if (projectMenu.current) projectMenu.current.open = false; changeView('detail'); }}>工程详情</Button></div>
          <label className="dfg-inline"><input type="checkbox" checked={all} onChange={e => setAll(e.target.checked)}/>跨工作区工程</label>
          <Input type="search" aria-label="搜索工程" placeholder="搜索工程" value={query} onChange={e => setQuery(e.target.value)}/>
          <div className="dfg-actions"><Input aria-label="工程名称" placeholder="新工程名称" value={name} onChange={e => setName(e.target.value)}/><Button size="sm" type="button" disabled={busy || !name.trim() || !workspace} onClick={() => void mutate('create', { name }, null)}>创建工程</Button></div>
          {workspaceTools}
        </div>
      </details>
    </aside>
    <div className="dfg-project-main">
    <SegmentedTabs items={tabItems} value={view} onChange={changeView} label="工程视图" className="dfg-view-tabs"/>
    {busy ? <span role="status" className="dfg-sr-only">工程请求中</span> : null}{error ? <p role="alert" className="dfg-error">{error}</p> : null}
    {operationId ? <Button onClick={() => { changeView('timeline'); setTimelineMode('operations'); }}>核对最近操作</Button> : null}
    <section role="tabpanel" id="forge-panel-plan" aria-labelledby="forge-tab-plan" hidden={view !== 'plan'} className="dfg-view-panel">
    {project ? <>
      <div className="dfg-plan-progress"><div><span>{completed}/{activeTasks.length} 已完成{doing ? ` · ${doing} 进行中` : ''}</span><span>{percent}%</span></div><progress aria-label="任务完成进度" max={Math.max(1, activeTasks.length)} value={completed}/></div>
      <TaskPanel sourceSession={project.todoSource?.sessionId} tasks={activeTasks} sessions={sessions} revision={project.revision} busy={busy} navigate={task => drill({ projectId: project.id, taskId: task.id, label: task.title })}
        save={async (task, fields, revision) => !!await mutate('task_manage', { taskId: task.id, ...(task.coordination ? { taskRevision: task.coordination.revision } : {}), ...fields }, { ...project, revision }, true)} />
      <details className="dfg-plan-tools"><summary>计划管理</summary>
        {project.tasks.some(t => t.archived) ? <details><summary>已归档任务</summary><TaskPanel tasks={project.tasks.filter(t => t.archived)} sessions={sessions} sourceSession={project.todoSource?.sessionId} revision={project.revision} busy={busy} save={async () => false} navigate={task => drill({projectId:project.id,taskId:task.id,label:task.title})}/></details> : null}
        {project.todoSource ? <details className="dfg-todo-source"><summary>Todo 来源 · {project.todoSource.todos.length} 项</summary>
          <p className="dfg-status dfg-break">会话 {project.todoSource.sessionId}{project.todoSource.turn === null || project.todoSource.turn === undefined ? '' : ` · 第 ${project.todoSource.turn} 轮`}{project.todoSource.writes && project.todoSource.writes > 1 ? ` · 合并 ${project.todoSource.writes} 次写入` : ''}</p>
          <InfoTip label="Todo 来源说明">这是原始计划快照。工程任务的修改不回写会话 Todo。</InfoTip>
          <ol aria-label="引用的 Todo 快照">{project.todoSource.todos.map((todo,index)=><li key={index}><span>{todo.status === 'completed' ? '已完成' : todo.status === 'in_progress' ? '进行中' : '待处理'}</span> · {todo.content}</li>)}</ol>
        </details> : null}
      <Button size="sm" onClick={() => drill({ projectId: project.id, label: project.name })}>施工记录</Button>
      <details className="dfg-new-task"><summary>新增任务</summary>
      <label>任务名称<Input aria-label="新增任务标题" value={title} onChange={e => setTitle(e.target.value)}/>
        </label>
        <label>任务备注<textarea aria-label="新增任务备注" value={note} onChange={e => setNote(e.target.value)}/>
        </label>
        <Button type="button" disabled={busy || !title.trim()} onClick={() => void mutate('task_add', {
            title, note
        })}>新增任务</Button>
      </details>
      <details>
        <summary>关联批次到多个任务</summary>
        <label>批次编号<Input aria-label="关联批次编号" inputMode="numeric" value={batch} onChange={e => setBatch(e.target.value)}/>
        </label>{project.tasks.map(t => <label className="dfg-inline" key={t.id}>
            <input type="checkbox" aria-label={`关联任务 ${t.title}`} checked={selected.includes(t.id)} onChange={e => setSelected(s => e.target.checked ? [...s, t.id] : s.filter(id => id !== t.id))}/>{t.title}</label>)}<Button type="button" disabled={busy || !selected.length || !Number.isSafeInteger(Number(batch)) || Number(batch) < 1} onClick={() => void linkTasks()}>关联选中任务</Button>{project.links.map(l => <Button type="button" className="dfg-link" key={`${l.taskId}:${l.batchId}`} aria-label={`查看关联批次 #${l.batchId}`} onClick={() => drill({ projectId: project.id, batch: l.batchId, label: project.name })}>#{l.batchId} → {project.tasks.find(t => t.id === l.taskId)?.title ?? l.taskId}</Button>)}</details>
      </details>
    </> : todoPlans[0] ? <section className="dfg-plan-preview" aria-label="最新计划">
      <p className="dfg-status"><span className="dfg-badge">{todoPlans[0].tasks.filter(t => t.status === 'done').length}/{todoPlans[0].tasks.length} 完成</span></p>
      <h3 className="dfg-break">{todoPlans[0].name}</h3>
      <ol className="dfg-plan-tasks" aria-label="最新计划任务">{todoPlans[0].tasks.map(t => <li key={t.id} className={`dfg-plan-task dfg-task-${t.status}`}>
        <span className={`dfg-kind-dot ${t.status === 'done' ? 'create' : t.status === 'blocked' ? 'delete' : t.status === 'doing' ? 'rollback' : ''}`} aria-hidden="true"/>
        <span className="dfg-break">{t.title}</span>
        <span className="dfg-status">{t.status === 'done' ? '已完成' : t.status === 'doing' ? '进行中' : t.status === 'blocked' ? '阻塞' : '待处理'}</span>
      </li>)}</ol>
    </section> : <p className="dfg-empty">{busy ? '正在读取计划…' : projects.length === 0 ? '暂无工程' : '选择工程查看任务'}</p>}
    </section>
    <section role="tabpanel" id="forge-panel-files" aria-labelledby="forge-tab-files" hidden={view !== 'files'} className="dfg-view-panel">
        {project && overview ? <details open className="dfg-file-group"><summary><span>变更文件</span><span className="dfg-row-stats">{overview.files.length} 个<LineCounts value={overview.lineChanges}/></span></summary>
          {overview.files.map(f => <div className="dfg-file-entry" key={f.file}><Button className="dfg-file-row" aria-label={`查看文件历史 ${f.file}`} title={f.file} onClick={() => drill({ projectId: project.id, file: f.file, label: f.file })}><Glyph name="file"/><span className="dfg-file-name">{f.file}</span></Button><span className="dfg-row-stats">{f.count} 次<LineCounts value={f.lineChanges}/></span></div>)}
          {!overview.files.length ? <p className="dfg-empty">暂无改动文件</p> : null}
        </details> : <p className="dfg-empty">{project ? '正在读取文件…' : '选择工程查看文件'}</p>}
    </section>
    <section role="tabpanel" id="forge-panel-timeline" aria-labelledby="forge-tab-timeline" hidden={view !== 'timeline'} className="dfg-view-panel">
      {timelineMode === 'operations' ? <Button className="dfg-back-link" onClick={() => setTimelineMode('changes')}>← 返回施工线</Button> : null}
      {view === 'timeline' && timelineMode === 'operations' ? <OperationsPanel workspace={workspace} projectId={project?.id} initialId={operationId} onBatch={batch => drill({ projectId: project?.id ?? '', batch, label: `批次 #${batch}` })} /> : null}
      {view === 'timeline' && timelineMode === 'changes' && !hasDetail ? children : null}{hasDetail && timelineMode === 'changes' ? <Button onClick={() => changeView('detail')}>返回批次详情</Button> : null}
    </section>
    <section role="tabpanel" id="forge-panel-git" aria-labelledby="forge-tab-git" hidden={view !== 'git'} className="dfg-view-panel">
        <GitPanel workspace={project?.workspace ?? workspace} active={view === 'git'} openGitTab={openGitTab} />
    </section>
    <section role="tabpanel" id="forge-panel-detail" aria-labelledby="forge-tab-detail" hidden={view !== 'detail'} className="dfg-view-panel">
      {view === 'detail' && hasDetail ? children : null}
      {project && !hasDetail ? <section className="dfg-project-info" aria-label="工程信息"><h4>工程信息</h4>
        <dl className="dfg-record-fields">
          {project.todoSource ? <><dt>来源会话</dt><dd>{sessionLabel(project.todoSource.sessionId)}</dd></> : null}
          <dt>工作区</dt><dd>{project.workspace.split(/[\\/]/).filter(Boolean).at(-1)}</dd>
          <dt>更新</dt><dd><RelativeTime value={Math.max(project.updatedAt ?? 0, overview?.lastActivity ?? 0)}/></dd>
          <dt>根目录</dt><dd>{project.workspace}</dd>
        </dl>
        {overview ? <details open className="dfg-participants"><summary>参与者</summary>{overview.actors.map(a => <div key={a.actor} className="dfg-participant-entry"><Button className="dfg-participant" aria-label={`查看贡献者施工 ${a.actor}`} onClick={() => drill({ projectId: project.id, actor: a.actor, label: sessionLabel(a.actor) })}><Glyph name="user"/><span title={a.actor}>{sessionLabel(a.actor)}</span></Button><span className="dfg-row-stats">{a.batches} 批<LineCounts value={a.lineChanges}/></span></div>)}</details> : null}
      </section> : null}
      <details className="dfg-report-details"><summary>验收报告</summary>

      {project ? <>
        <InfoTip label="验收报告说明">报告保存提交时的证据快照。人工接受不等于机器检查通过。</InfoTip>
        <label>结论<textarea aria-label="报告结论" value={conclusion} onChange={e => setConclusion(e.target.value)}/>
        </label>
        <label>问题（每行一条）<textarea aria-label="报告问题" value={issues} onChange={e => setIssues(e.target.value)}/>
        </label>
        <select aria-label="报告状态" value={reportStatus} onChange={e => setReportStatus(e.target.value)}>
        <option value="draft">draft · 草稿</option>
        <option value="review">review · 待审</option>
        <option value="accepted">accepted · 人工接受</option>
        </select>
        {reportStatus === 'accepted' ? <p className="dfg-consequence">提交后工程标记为已验收，并永久保留本次证据快照。</p> : null}
        <Button type="button" disabled={busy || !conclusion.trim() || (reportStatus === 'accepted' && project.tasks.some(t => t.status !== 'done'))} onClick={() => void mutate('report', {
            conclusion, issues: issues.split('\n').map(s => s.trim()).filter(Boolean), status: reportStatus
        })}>提交报告</Button>{project.reports.map(r => <section key={r.id}>
            <p>{r.status} · {r.conclusion}</p>
            <ul>{r.issues.map((i, n) => <li key={n}>{i}</li>)}</ul>
            <p className="dfg-status">提交者：{r.submittedBy ?? '历史记录未署名'}</p>
            {r.evidence ? <details><summary>冻结证据 · 工程 r{r.evidence.projectRevision} · {r.evidence.batches.length} 批</summary>
                {r.evidence.batches.map(b => <div key={b.id}>
                    <Button type="button" className="dfg-link" aria-label={`查看报告证据批次 #${b.id}`} onClick={() => drill({ projectId: project.id, batch: b.id, label: '报告证据' })}>批次 #{b.id}</Button>
                    {b.nodes.map(n => <p key={n.node} className="dfg-status dfg-break">{n.node} · {n.file} · {n.before ?? '不存在'} → {n.after ?? '不存在'}</p>)}
                </div>)}
                {r.evidence.verification.length ? r.evidence.verification.map(v => <p key={v.id} className="dfg-status dfg-break">验证 {v.id} · 记录 {v.recorded} · 提交时 {v.effective}{v.applicable ? '' : ` · 漂移 ${v.drifted.join('、')}`}</p>) : <p className="dfg-status">提交时没有关联的机器验证记录。</p>}
            </details> : <p className="dfg-status">旧报告未捕获证据清单，不补造历史证据。</p>}
            </section>)}</> : <p className="dfg-status">选择工程查看工程信息与验收报告；从施工线选择批次查看快照详情。</p>}
      </details>
    </section>
    </div>
  </section>;
}
