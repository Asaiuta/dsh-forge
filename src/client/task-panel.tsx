import React, { useEffect, useRef, useState } from 'react'
import { Button, Input } from '@deepseek-ai/dsh-client-ui-primitives'
import { InfoTip } from './info-tip'
import { Glyph, RelativeTime } from './workbench-ui'

export interface Task {
  id: string; title: string; note?: string; status: string; archived?: boolean
  createdAt?: number; updatedAt?: number
  coordination?: { revision: number; owner: string | null; dependencies: string[]
    evidence?: { summary: string; check: string; recordedBy: string; recordedAt: number; kind: string }
    handoff?: { from: string; to: string; reason: string; at: number; by?: string } }
}
export interface TaskSession { id: string; label: string }
const labels: Record<string, string> = { pending: '待办', doing: '进行中', done: '完成', blocked: '阻塞' }
type Mode = 'edit' | 'claim' | 'handoff' | 'complete' | 'release' | 'evidence'
export function TaskPanel({ tasks, sessions, revision, busy, save, navigate, sourceSession }: {
  tasks: Task[]; sessions: TaskSession[]; revision: number; busy: boolean
  save(task: Task, fields: Record<string, unknown>, revision: number): Promise<boolean>
  navigate(task: Task): void
  sourceSession?: string
}) {
  return <div className="dfg-task-list">{tasks.map((task, index) => <TaskRow key={task.id} {...{ task, tasks, sessions, revision, busy, save, navigate, index, sourceSession }} />)}</div>
}
function TaskRow({ task, tasks, sessions, revision, busy, save, navigate, index, sourceSession }: {
  task: Task; tasks: Task[]; sessions: TaskSession[]; revision: number; busy: boolean
  save(task: Task, fields: Record<string, unknown>, revision: number): Promise<boolean>; navigate(task: Task): void
  index: number; sourceSession?: string
}) {
  const [expanded, setExpanded] = useState(false)
  const [mode, setMode] = useState<Mode | null>(null), [baseline, setBaseline] = useState({ task, revision })
  const [title, setTitle] = useState(task.title), [note, setNote] = useState(task.note ?? ''), [status, setStatus] = useState(task.status)
  const [coordinated, setCoordinated] = useState(!!task.coordination), [dependencies, setDependencies] = useState<string[]>([])
  const [target, setTarget] = useState(''), [reason, setReason] = useState(''), [summary, setSummary] = useState(''), [check, setCheck] = useState(''), [next, setNext] = useState('')
  const [error, setError] = useState(''), form = useRef<HTMLFormElement>(null), trigger = useRef<HTMLElement | null>(null)
  const owner = task.coordination?.owner, evidence = task.coordination?.evidence, handoff = task.coordination?.handoff
  const sessionLabel = (id: string) => sessions.find(s => s.id === id)?.label ?? id
  useEffect(() => { if (mode && mode !== 'evidence') form.current?.querySelector<HTMLElement>('input,textarea,select,button')?.focus() }, [mode])
  function open(value: Mode, element: HTMLElement) {
    trigger.current = element; setBaseline({ task: structuredClone(task), revision }); setError('')
    setTitle(task.title); setNote(task.note ?? ''); setStatus(task.status); setCoordinated(!!task.coordination)
    setDependencies(task.coordination?.dependencies ?? []); setTarget(''); setReason(''); setSummary(''); setCheck(''); setNext(''); setMode(value)
  }
  function close() { setMode(null); trigger.current?.focus() }
  const missing = (task.coordination?.dependencies ?? []).filter(id => { const t = tasks.find(t => t.id === id); return t?.status !== 'done' || !t.coordination?.evidence })
  const nextTasks = tasks.filter(t => t.id !== task.id && !t.archived && t.coordination && t.status === 'pending' && !t.coordination.owner
    && t.coordination.dependencies.every(id => id === task.id || tasks.some(d => d.id === id && d.status === 'done' && d.coordination?.evidence)))
  const needsSession = mode === 'claim' || mode === 'handoff' || mode === 'edit' && coordinated && !baseline.task.coordination && baseline.task.status === 'doing'
  async function submit(e: React.FormEvent) {
    e.preventDefault(); if (busy) return
    const fields: Record<string, unknown> = {}
    if (mode === 'edit') {
      Object.assign(fields, { title, note })
      if (coordinated) Object.assign(fields, { ...(!baseline.task.coordination ? { coordinated: true } : {}), dependencies })
      else fields.status = status
    } else {
      fields.taskAction = mode
      if (mode === 'handoff') Object.assign(fields, { expectedOwner: baseline.task.coordination?.owner, reason })
      if (mode === 'release') fields.reason = reason
      if (mode === 'complete') {
        fields.evidence = { summary, check }
        if (next) {
          const picked = nextTasks.find(t => t.id === next)
          if (!picked) { setError('下一任务已变化，请重新选择'); return }
          Object.assign(fields, { taskAction: 'advance', nextTaskId: next, nextTaskRevision: picked.coordination!.revision })
        }
      }
    }
    if (needsSession) fields.targetSessionId = target
    try { if (await save(baseline.task, fields, baseline.revision)) close() }
    catch (cause) { setError(cause instanceof Error ? cause.message : String(cause)) }
  }
  const primary: Mode = !task.coordination ? 'edit' : task.status === 'doing' ? 'complete' : task.status === 'done' ? 'evidence' : 'claim'
  const primaryText = { edit: '编辑', claim: '分配', complete: '完成', evidence: '查看依据', handoff: '交接', release: '释放' }
  const actor = owner ?? evidence?.recordedBy ?? sourceSession
  return <article className={`dfg-task-row dfg-task-status-${task.status}`} aria-label={`任务 ${task.title}`}>
    <button className="dfg-task-disclosure" type="button" aria-label={`查看任务 ${task.title}`} aria-describedby={`task-meta-${task.id}`} aria-expanded={expanded} aria-controls={`task-actions-${task.id}`} onClick={() => setExpanded(value => !value)}>
      <Glyph name={task.status === 'done' ? 'check' : task.status === 'doing' ? 'arrow' : task.status === 'blocked' ? 'blocked' : 'circle'} className={`dfg-state-${task.status}`}/>
      <span className="dfg-task-copy"><span className="dfg-task-title">{/^\s*\d+[.)、]/.test(task.title) ? '' : `${index + 1}. `}{task.title}</span>
        <span className="dfg-task-meta" id={`task-meta-${task.id}`}><span>{task.status === 'done' ? '已完成' : task.status === 'pending' ? '待处理' : labels[task.status]}</span>{actor ? <span title={actor}>{actor === 'forge-projects-http' ? '管理界面' : sessionLabel(actor)}</span> : null}{task.updatedAt ? <RelativeTime value={task.updatedAt}/> : null}{missing.length ? <span>等待 {missing.length} 项</span> : null}{task.archived ? <span>已归档</span> : null}</span>
      </span>
    </button>
    <div id={`task-actions-${task.id}`} className="dfg-task-expanded" hidden={!expanded}>
      <div className="dfg-actions">
        <Button size="sm" disabled={busy || !!task.archived && primary !== 'evidence' || primary === 'claim' && missing.length > 0} onClick={e => open(primary, e.currentTarget)}>{primaryText[primary]}</Button>
        {owner && !task.archived ? <Button size="sm" disabled={busy} onClick={e => open('handoff', e.currentTarget)}>交接</Button> : null}
        <select className="dfg-task-more" aria-label={`更多操作 ${task.title}`} value="" disabled={busy} onChange={e => {
          const value = e.target.value; if (value === 'history') navigate(task); else if (value) open(value as Mode, e.currentTarget)
        }}><option value="">更多</option>{primary !== 'edit' && !task.archived ? <option value="edit">编辑任务与依赖</option> : null}{owner && !task.archived ? <option value="release">释放任务</option> : null}<option value="history">查看施工</option></select>
      </div>
    {task.note && !mode ? <p className="dfg-task-note">{task.note}</p> : null}
    {missing.length ? <details><summary>等待 {missing.length} 项前置任务</summary><ul>{missing.map(id => <li key={id}>{tasks.find(t => t.id === id)?.title ?? id}</li>)}</ul></details> : null}
    {handoff && !mode ? <details><summary>最近交接</summary><p className="dfg-break">{sessionLabel(handoff.from)} → {sessionLabel(handoff.to)}</p><p>{handoff.reason}</p></details> : null}
    {mode === 'evidence' ? <section className="dfg-task-form" aria-label={`完成依据 ${task.title}`}>
      <div className="dfg-section-bar"><strong>完成依据</strong><InfoTip label="完成依据说明">由提交者填写，不代表编译器或测试自动认证。</InfoTip><Button size="sm" onClick={close}>收起</Button></div>
      {evidence ? <dl className="dfg-record-fields"><dt>结论</dt><dd>{evidence.summary}</dd><dt>检查</dt><dd>{evidence.check}</dd><dt>提交者</dt><dd>{evidence.recordedBy === 'forge-projects-http' ? '管理界面' : sessionLabel(evidence.recordedBy)}</dd><dt>时间</dt><dd>{new Date(evidence.recordedAt).toLocaleString()}</dd></dl> : <p>暂无完成依据</p>}
    </section> : mode ? <form ref={form} className="dfg-task-form" aria-label={`${primaryText[mode]}任务 ${task.title}`} onSubmit={submit}>
      {mode === 'edit' ? <>
        <label>任务名称<Input aria-label={`任务标题 ${task.title}`} required maxLength={20000} value={title} onChange={e => setTitle(e.target.value)} /></label>
        <label>备注<textarea aria-label={`任务备注 ${task.title}`} value={note} onChange={e => setNote(e.target.value)} /></label>
        {!baseline.task.coordination ? <><label>状态<select aria-label={`任务状态 ${task.title}`} value={status} disabled={coordinated} onChange={e => setStatus(e.target.value)}>{Object.entries(labels).map(([value, label]) => <option key={value} value={value}>{label}</option>)}</select></label>
          {['pending', 'doing'].includes(baseline.task.status) ? <label className="dfg-inline"><input type="checkbox" checked={coordinated} onChange={e => setCoordinated(e.target.checked)} />启用协作</label> : null}</> : null}
        {coordinated ? <fieldset className="dfg-dependencies"><legend>前置任务</legend>{tasks.filter(t => t.id !== task.id && t.coordination).map(t => <label key={t.id} className="dfg-inline"><input type="checkbox" checked={dependencies.includes(t.id)} onChange={e => setDependencies(old => e.target.checked ? [...old, t.id] : old.filter(id => id !== t.id))} />{t.title}</label>)}{!tasks.some(t => t.id !== task.id && t.coordination) ? <span>无可选任务</span> : null}</fieldset> : null}
      </> : null}
      {needsSession ? <label>{mode === 'handoff' ? '接手会话' : '执行会话'}<select required value={target} onChange={e => setTarget(e.target.value)}><option value="">选择会话</option>{sessions.filter(s => mode !== 'handoff' || s.id !== baseline.task.coordination?.owner).map(s => <option key={s.id} value={s.id}>{s.label}</option>)}</select></label> : null}
      {mode === 'handoff' || mode === 'release' ? <label>{mode === 'handoff' ? '交接原因与下一步' : '释放原因'}<textarea required maxLength={2000} value={reason} onChange={e => setReason(e.target.value)} /></label> : null}
      {mode === 'handoff' ? <p className="dfg-consequence">交接后，原会话不能继续向此任务写入。</p> : null}
      {mode === 'complete' ? <>
        <label>完成结论<textarea required maxLength={2000} value={summary} onChange={e => setSummary(e.target.value)} /></label>
        <label>检查方式与结果<textarea required maxLength={2000} value={check} onChange={e => setCheck(e.target.value)} /></label>
        <label>下一任务<select value={next} onChange={e => setNext(e.target.value)}><option value="">仅完成当前任务</option>{nextTasks.map(t => <option key={t.id} value={t.id}>{t.title}</option>)}</select></label>
        <p className="dfg-consequence">提交后保存完成依据，任务不能直接恢复待办。</p>
      </> : null}
      {error ? <p role="alert" className="dfg-error">{error}</p> : null}
      <div className="dfg-actions"><Button variant="primary" type="submit" disabled={busy}>{mode === 'edit' ? '保存任务' : mode === 'complete' ? next ? '完成并领取下一项' : '完成任务' : mode === 'handoff' ? '确认交接' : mode === 'release' ? '释放任务' : '分配任务'}</Button><Button type="button" disabled={busy} onClick={close}>取消</Button></div>
    </form> : null}
    </div>
  </article>
}
