import React, { useEffect, useRef, useState } from 'react'
import { Button, Input } from '@deepseek-ai/dsh-client-ui-primitives'
import { jsonRequest } from './http'
import { Glyph, RelativeTime } from './workbench-ui'
import { InfoTip } from './info-tip'

const statuses = { open: '待处理', in_progress: '进行中', blocked: '阻塞', done: '完成' }
type Status = keyof typeof statuses
type Topic = { text: string; actor: string; updatedAt: number }
type Todo = Topic & { id: number; status: Status }
type Summary = { projectId: string; name: string; shared: boolean; initialized: boolean; revision: number; archived: boolean; open: number; todoCount: number }
type Plan = Summary & { todos: Todo[]; layers: Record<string,string>; topicCount: number; participantCount: number }
type Page = Plan & { projects: Summary[]; topics: Topic[]; participants:string[]; nextOffset?: number; canvas: Canvas }
type Canvas = {
  scanned: number; scanComplete: boolean; truncated: boolean; unknownImports: number; unresolved: number; historical: number
  layers: {name:string; files:number}[]; links: {from:string; to:string; count:number}[]
  issues: {path:string; line:number; spec:string; evidence:string; target?:string; batch?:number}[]
}
type Scope = { workspace:string; sessionId:string; projectId:string; select:(id:string)=>void }
type Pick = { project:string; [key:string]:string|number }

async function getPage(scope:Scope, request:Pick, signal:AbortSignal) {
  const query=new URLSearchParams({sessionId:scope.sessionId,workspace:scope.workspace})
  if (scope.projectId && request.project!=='list') query.set('projectId',scope.projectId)
  for (const [key,value] of Object.entries(request)) query.set(key,String(value))
  return jsonRequest<Page>('/forge-ledger',query.toString(),undefined,signal)
}

const MAX_PAGINATION_OFFSET = 10_000

async function pages(scope:Scope,request:Pick,field:'todos'|'projects'|'topics'|'participants',signal:AbortSignal) {
  const page=await getPage(scope,request,signal)
  let offset=page.nextOffset
  while (offset!==undefined) {
    if (offset > MAX_PAGINATION_OFFSET) {
      throw new Error(`分页偏移超出上限（${MAX_PAGINATION_OFFSET}），请缩小范围或刷新。`)
    }
    const next=await getPage(scope,{...request,offset},signal)
    if (next.revision!==page.revision || next.projectId!==page.projectId) {
      throw new Error('读取期间工程已更新，请刷新。')
    }
    if (next.nextOffset!==undefined && next.nextOffset<=offset) {
      throw new Error('工程分页偏移未前进，已中止读取。')
    }
    page[field].push(...next[field] as never[])
    offset=next.nextOffset
  }
  return page
}

function Task({row,disabled,save}:{row:Todo;disabled:boolean;save:(args:Pick)=>Promise<boolean>}) {
  const [text,setText]=useState(row.text)
  const [status,setStatus]=useState(row.status)
  return <details className="dfg-task" data-status={row.status}>
    <summary><Glyph name={row.status==='done'?'check':row.status==='blocked'?'blocked':'circle'}/>
      <span><strong>{row.text}</strong><small>{statuses[row.status]} · {row.actor} · <RelativeTime value={row.updatedAt}/></small></span>
      <span className="dfg-ledger-meta">#{row.id}</span>
    </summary>
    <form className="dfg-project-form" onSubmit={e=>{e.preventDefault();void save({project:'todo',text,status,todoId:row.id})}}>
      <Input aria-label={'任务 '+row.id} value={text} disabled={disabled} onChange={e=>setText(e.target.value)}/>
      <select aria-label={'状态 '+row.id} disabled={disabled} value={status} onChange={e=>setStatus(e.target.value as Status)}>
        {Object.entries(statuses).map(([value,label])=><option key={value} value={value}>{label}</option>)}
      </select>
      <Button type="submit" disabled={disabled||!text.trim()||(text===row.text&&status===row.status)}>保存</Button>
    </form>
  </details>
}

function Architecture({canvas,onBatch}:{canvas:Canvas;onBatch:(id:number)=>void}) {
  const [active,setActive]=useState('')
  const rows=canvas.links.filter(link=>!active||link.from===active||link.to===active)
  const max=Math.max(...rows.map(link=>link.count),1)
  return <section aria-label="工程分层" className="dfg-plan">
    <div className="dfg-section-bar"><strong>依赖画布</strong><span>扫描 {canvas.scanned} 个文件</span>
      <InfoTip label="静态分析范围">按路径最长前缀分层。未配置的文件按首级目录分组。仅显示静态跨层依赖，动态导入和未解析的包不计入断链。</InfoTip>
    </div>
    {!canvas.scanComplete||canvas.truncated?<p className="dfg-status">扫描或显示已达上限，结果不完整。</p>:null}
    <div className="dfg-layers" role="group" aria-label="按层筛选">
      {canvas.layers.map(layer=><Button key={layer.name} aria-pressed={active===layer.name} onClick={()=>setActive(active===layer.name?'':layer.name)}>{layer.name} · {layer.files}</Button>)}
    </div>
    {rows.length ? <div className="dfg-flows">{rows.map((link,i)=><div key={i} className="dfg-flow">
      <span>{link.from}</span><span className="dfg-flow-line" aria-hidden="true"><i style={{width:100*link.count/max+'%'}}/></span>
      <span>→ {link.to}</span><strong>{link.count}</strong>
    </div>)}</div>:<p className="dfg-status">当前范围内没有解析到跨层引用。</p>}
    <div className="dfg-section-bar"><strong>断链体检</strong><span>本地待查 {canvas.unresolved} · 有快照 {canvas.historical}</span></div>
    {canvas.issues.map((issue,i)=><div key={i} className="dfg-link-issue">
      <span>{issue.path} · L{issue.line}</span><strong>{issue.target??issue.spec}</strong>
      {issue.batch?<Button className="dfg-link" onClick={()=>onBatch(issue.batch!)}>原文件快照 #{issue.batch}</Button>:<small>本地引用未解析</small>}
    </div>)}
    {canvas.unknownImports?<p className="dfg-status">另有 {canvas.unknownImports} 个包或动态引用未解析。</p>:null}
  </section>
}

export function ProjectPanel(props:Scope & {files:boolean;onBatch:(id:number)=>void}) {
  const {sessionId,workspace,projectId,select,files,onBatch}=props
  const [plan,setPlan]=useState<Plan>()
  const [canvas,setCanvas]=useState<Canvas>()
  const [projects,setProjects]=useState<Summary[]>([])
  const [topics,setTopics]=useState<Topic[]>([]), [members,setMembers]=useState<string[]>([])
  const [refresh,update]=useState(0), [error,setError]=useState(''), [busy,setBusy]=useState(false)
  const [editing,setEditing]=useState(false), [search,setSearch]=useState(''), [name,setName]=useState('')
  const [task,setTask]=useState(''), [topic,setTopic]=useState(''), [layer,setLayer]=useState(''), [prefix,setPrefix]=useState('')
  const [confirm,setConfirm]=useState<Pick>()
  const mutation=useRef<AbortController|null>(null)
  useEffect(()=>()=>{mutation.current?.abort()},[sessionId,workspace,projectId])
  useEffect(()=>{
    const c=new AbortController()
    const load=async()=>{
      setBusy(true);setError('')
      try {
        const info=await pages(props,{project:'info'},'todos',c.signal)
        const extra=files?await getPage(props,{project:'canvas'},c.signal):undefined
        const comments=!files&&info.topicCount?await pages(props,{project:'topics'},'topics',c.signal):undefined
        const people=!files&&info.participantCount?await pages(props,{project:'members'},'participants',c.signal):undefined
        if ([extra,comments,people].some(p=>p&&p.revision!==info.revision)) throw Error('工程已更新，请刷新。')
        if (!c.signal.aborted) {setPlan(info);setCanvas(extra?.canvas);setTopics(comments?.topics??[]);setMembers(people?.participants??[])}
      } catch(e) {if (!c.signal.aborted) setError(String(e))}
      finally {if (!c.signal.aborted) setBusy(false)}
    }
    void load()
    return ()=>c.abort()
  },[sessionId,workspace,projectId,files,refresh])
  useEffect(()=>{
    if (!editing) return
    const c=new AbortController()
    void pages(props,{project:'list'},'projects',c.signal).then(result=>{if(!c.signal.aborted)setProjects(result.projects)})
      .catch(e=>{if(!c.signal.aborted)setError(String(e))})
    return ()=>c.abort()
  },[editing,sessionId,workspace,projectId,refresh])
  async function save(request:Pick) {
    if (!plan || busy || mutation.current) return false
    const controller=new AbortController()
    mutation.current=controller
    const creating=['create','register'].includes(request.project)
    setBusy(true);setError('')
    try {
      const data=await jsonRequest<Summary>('/forge-ledger','',{sessionId,workspace,...request,
        ...(creating?{}:{projectId:plan.projectId,revision:plan.revision})},controller.signal)
      if (controller.signal.aborted) return false
      setConfirm(undefined)
      if (request.project==='register') {
        select(data.projectId)
        setEditing(false)
        if (data.projectId===projectId) update(n=>n+1)
      }
      else update(n=>n+1)
      return true
    } catch(e) {
      if (!controller.signal.aborted) setError(String(e))
      return false
    } finally {
      if (mutation.current===controller) mutation.current=null
      if (!controller.signal.aborted) setBusy(false)
    }
  }
  const locked=busy||!!plan?.archived
  const choices=projects.filter(p=>p.name.toLowerCase().includes(search.trim().toLowerCase()))
  return <section className="dfg-plan" aria-label={files?'工程文件':'工程计划'} aria-busy={busy}>
    <div className="dfg-plan-head"><strong title={plan?.name}>{plan?.name??'当前工程'}</strong>
      <span className="dfg-status">{plan?.archived?'已归档':plan?.shared?'工作区共享':'本会话'}</span>
      <Button type="button" aria-expanded={editing} disabled={busy} onClick={()=>{setEditing(x=>!x);setConfirm(undefined)}}>管理</Button>
      <Button className="dfg-icon-button" aria-label="刷新工程" disabled={busy} onClick={()=>{setConfirm(undefined);update(n=>n+1)}}><Glyph name="refresh"/></Button>
    </div>
    {error?<p className="dfg-error dfg-break" role="alert">{error}</p>:null}
    {busy?<p role="status" className="dfg-status">正在同步工程…</p>:null}
    {editing?<section className="dfg-plan dfg-management">
      <Input aria-label="搜索工程" placeholder="搜索工程" value={search} onChange={e=>setSearch(e.target.value)}/>
      <div className="dfg-choices">{choices.map(p=><Button key={p.projectId} disabled={busy} aria-pressed={plan?.projectId===p.projectId}
        onClick={()=>{setEditing(false);select(p.shared?p.projectId:'')}}><span>{p.name}</span><small>{p.archived?'已归档':p.shared?'共享':'本会话'}</small></Button>)}</div>
      <form className="dfg-project-form" onSubmit={e=>{e.preventDefault();void save({project:'register',name})}}>
        <Input aria-label="新工程名称" placeholder="新工程名称" value={name} onChange={e=>setName(e.target.value)}/>
        <Button type="submit" disabled={busy||!name.trim()}>新建共享工程</Button>
      </form>
      <p className="dfg-status">共享工程的计划和话题对本工作区其他会话可见。账本仍按会话隔离。</p>
      {plan?.initialized?<div className="dfg-actions">
        {plan.archived?<Button disabled={busy} onClick={()=>void save({project:'restore'})}>恢复工程</Button>:
          <Button disabled={busy} onClick={()=>setConfirm({project:'archive'})}>归档工程</Button>}
      </div>:null}
    </section>:null}
    {confirm?<div className="dfg-plan dfg-management" role="group" aria-label="确认工程操作">
      <p>{confirm.project==='archive'?'归档后将暂停此工程的计划编辑，保留任务、话题与工作区文件。':'移除分层规则 '+confirm.prefix+'，文件将按剩余规则分组。'}</p>
      <div className="dfg-actions"><Button disabled={busy} onClick={()=>void save(confirm)}>确认{confirm.project==='archive'?'归档':'移除'}</Button><Button disabled={busy} onClick={()=>setConfirm(undefined)}>取消</Button></div>
    </div>:null}
    {plan&&!plan.initialized?<Button disabled={busy} onClick={()=>void save({project:'create'})}>启用本会话计划</Button>:null}
    {plan&&files&&canvas?<>
      <Architecture key={plan.revision} canvas={canvas} onBatch={onBatch}/>
      {plan.initialized?<details><summary>编辑分层规则 · {Object.keys(plan.layers).length}</summary>
        {Object.entries(plan.layers).map(([prefix,label])=><div className="dfg-plan-head" key={prefix}><strong>{prefix} → {label}</strong><Button disabled={locked} onClick={()=>setConfirm({project:'unlayer',prefix})}>移除</Button></div>)}
        <form className="dfg-project-form" onSubmit={e=>{e.preventDefault();void save({project:'layer',prefix,name:layer}).then(ok=>{if(ok){setPrefix('');setLayer('')}})}}>
          <Input aria-label="路径前缀" placeholder="路径前缀" value={prefix} onChange={e=>setPrefix(e.target.value)}/>
          <Input aria-label="层名称" placeholder="层名称" value={layer} onChange={e=>setLayer(e.target.value)}/>
          <Button type="submit" disabled={locked||!prefix.trim()||!layer.trim()}>保存分层</Button>
        </form>
      </details>:null}
    </>:null}
    {plan?.initialized&&!files?<>
      <div className="dfg-plan-head"><strong>施工计划</strong><span>完成 {plan.todoCount-plan.open} / {plan.todoCount}</span></div>
      <progress max={plan.todoCount||1} value={plan.todoCount-plan.open} aria-label="任务进度"/>
      <div>{plan.todos.map(row=><Task key={row.id+':'+row.updatedAt} row={row} disabled={locked} save={save}/>)}</div>
      {!plan.archived?<form className="dfg-project-form" onSubmit={e=>{e.preventDefault();void save({project:'todo',text:task}).then(ok=>{if(ok)setTask('')})}}>
        <Input aria-label="任务标题" placeholder="下一项任务" value={task} onChange={e=>setTask(e.target.value)}/>
        <Button disabled={locked||!task.trim()} type="submit">添加任务</Button>
      </form>:null}
      <details><summary>参与者 · {members.length}</summary>{members.map(m=><div className="dfg-participant-entry dfg-break" key={m}><Glyph name="user"/>{m}</div>)}</details>
      <div className="dfg-plan-head"><strong>施工话题</strong><span>{topics.length}</span></div>
      {!plan.archived?<form className="dfg-project-form" onSubmit={e=>{e.preventDefault();void save({project:'topic',text:topic}).then(ok=>{if(ok)setTopic('')})}}>
        <Input aria-label="话题内容" placeholder="记录讨论或阻塞原因" value={topic} onChange={e=>setTopic(e.target.value)}/>
        <Button disabled={locked||!topic.trim()} type="submit">发布</Button>
      </form>:null}
      {topics.map((t,i)=><div className="dfg-topic" key={i}>{t.text}<small>{t.actor} · <RelativeTime value={t.updatedAt}/></small></div>)}
    </>:null}
  </section>
}
