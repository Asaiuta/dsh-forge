import { createHash, randomUUID } from 'node:crypto'
import { existsSync, mkdirSync, readFileSync, readdirSync } from 'node:fs'
import path from 'node:path'
import { dataDir } from './data-dir.ts'
import { withFileLock } from './write-gates.ts'
import { canonicalWorkspace } from './fs-paths.ts'
import { atomicWrite, readLedgerTail, storeFor, type LedgerBatch, type BatchAttribution } from './ledger.ts'
import { listRecords, applicabilityOf, type VerificationRecord } from './verification.ts'
import { updateCoordination, validateCoordination, taskWritable, type TaskCoordination } from './task-coordination.ts'
import { operationFor, type OperationIdentity } from './operation-context.ts'
import { addLineStats, emptyLineStats, nodeLineStats, type LineStats } from './line-stats.ts'

export type ProjectStatus = 'active' | 'review' | 'accepted' | 'archived'
export type TaskStatus = 'pending' | 'doing' | 'done' | 'blocked'
export interface ProjectTask { id: string; title: string; note: string; status: TaskStatus; archived: boolean; createdAt: number; updatedAt: number; coordination?: TaskCoordination }
export interface ProjectLink { taskId: string; batchId: number }
export interface ProjectOverview {
  batches: number; tasks: Array<Pick<ProjectTask, 'id' | 'title' | 'note' | 'status' | 'archived' | 'coordination'>>
  actors: Array<{ actor: string; batches: number }>; files: Array<{ file: string; count: number }>
  lineChanges: { added: number; deleted: number; unavailable: number; method: string }
}
export interface ReportEvidence {
 version: 1; projectRevision: number; capturedAt: number
 batches: Array<{ id: number; actor: string; reason: string; ts: number; membership: 'direct' | 'linked'; attribution?: BatchAttribution; taskIds: string[]; nodes: Array<{ node: string; file: string; before: string | null; after: string | null }> }>
 verification: Array<{ id: string; sha256: string; batchIds: number[]; recorded: string; effective: string; applicable: boolean; drifted: string[]; record: VerificationRecord }>
}
export interface ProjectReport { id: string; createdAt: number; status: 'draft' | 'review' | 'accepted'; conclusion: string; issues: string[]; summary: ProjectOverview; evidence?: ReportEvidence; submittedBy?: string }
export interface TodoSource {
 sessionId: string; callId: string; capturedAt: number
 /** Turn number from `turn/start`; null when the host gave no turn information. */
 turn: number | null
 /** Every captured call for this plan, newest last; replay of any of them is a no-op. */
 callIds: string[]
 /** How many writes folded into this plan. */
 writes: number
 todos: Array<{content: string; status: 'pending' | 'in_progress' | 'completed'}>
}
export interface Project { id: string; name: string; workspace: string; status: ProjectStatus; createdAt: number; updatedAt: number; revision: number; tasks: ProjectTask[]; links: ProjectLink[]; reports: ProjectReport[]; todoSource?: TodoSource; lastOperation?: OperationIdentity & { revision: number } }
interface ProjectStore { version: 1; workspace: string; projects: Project[] }
const projectStatuses = ['active', 'review', 'accepted', 'archived'] as const
const taskStatuses = ['pending', 'doing', 'done', 'blocked'] as const
const fields: Record<string, readonly string[]> = {
 create: ['name'], list: ['query'], get: ['projectId'], overview: ['projectId'],
 update: ['projectId','revision','name','status'],
 task_add: ['projectId','revision','title','status','note','coordinated','dependencies'],
 task_update: ['projectId','revision','taskId','title','status','archived','note','coordinated','dependencies','taskAction','taskRevision','expectedOwner','targetSessionId','reason','evidence','nextTaskId','nextTaskRevision'],
 task_delete: ['projectId','revision','taskId','taskRevision'],
 link: ['projectId','revision','taskId','batchId'], unlink: ['projectId','revision','taskId','batchId'],
 report: ['projectId','revision','conclusion','issues','status'],
}
function object(value: unknown): asserts value is Record<string, unknown> {
 if (!value || typeof value !== 'object' || Array.isArray(value)) throw new Error('expected an object')
}
function text(value: unknown, label: string): string {
 if (typeof value !== 'string' || !value.trim() || value.length > 20000) throw new Error(`${label} must be a nonempty string (max 20000 characters)`)
 return value.trim()
}
function optionalText(value: unknown, label: string): string {
 if (typeof value !== 'string' || value.length > 20000) throw new Error(`${label} must be a string (max 20000 characters)`)
 return value.trim()
}
function integer(value: unknown, label: string): number {
 if (!Number.isSafeInteger(value) || (value as number) < 1) throw new Error(`${label} must be a positive safe integer`)
 return value as number
}
function choice<T extends string>(value: unknown, values: readonly T[], label: string): T {
 if (!values.includes(value as T)) throw new Error(`invalid ${label}: ${String(value)}`)
 return value as T
}
function complete(p: Project): void {
 if (p.tasks.some(t => t.status !== 'done')) throw new Error('accepted requires all tasks done, including archived tasks')
}
function validateProject(p: Project, workspace: string): void {
 object(p); text(p.id,'id'); text(p.name,'name'); integer(p.revision,'revision'); choice(p.status,projectStatuses,'status')
 if (p.todoSource !== undefined) {
  object(p.todoSource); text(p.todoSource.sessionId,'Todo sessionId'); text(p.todoSource.callId,'Todo callId')
  if (!Number.isFinite(p.todoSource.capturedAt) || !Array.isArray(p.todoSource.todos)) throw new Error('invalid Todo source storage')
  if (p.todoSource.turn !== null && p.todoSource.turn !== undefined && !Number.isSafeInteger(p.todoSource.turn)) throw new Error('invalid Todo turn')
  // Records written before turn tracking lack these fields; they are defaults, not corruption.
  if (p.todoSource.callIds !== undefined && (!Array.isArray(p.todoSource.callIds) || p.todoSource.callIds.some(id => typeof id !== 'string' || !id))) throw new Error('invalid Todo call history')
  if (p.todoSource.writes !== undefined && (!Number.isSafeInteger(p.todoSource.writes) || p.todoSource.writes < 1)) throw new Error('invalid Todo write count')
  for (const todo of p.todoSource.todos) { object(todo); if (typeof todo.content !== 'string' || !todo.content.trim()) throw new Error('invalid Todo content'); choice(todo.status,['pending','in_progress','completed'],'Todo status') }
 }
 if (p.workspace !== workspace || !Number.isFinite(p.createdAt) || !Number.isFinite(p.updatedAt) || !Array.isArray(p.tasks) || !Array.isArray(p.links) || !Array.isArray(p.reports)) throw new Error('invalid project storage')
 const ids = new Set<string>()
 for (const t of p.tasks) {
  object(t); text(t.id,'task id'); text(t.title,'title'); optionalText(t.note,'note'); choice(t.status,taskStatuses,'task status')
  if (ids.has(t.id) || typeof t.archived !== 'boolean' || !Number.isFinite(t.createdAt) || !Number.isFinite(t.updatedAt)) throw new Error('invalid task storage')
  ids.add(t.id)
 }
 const links = new Set<string>()
 for (const l of p.links) {
  object(l); integer(l.batchId,'batchId'); const key = `${l.taskId}:${l.batchId}`
  if (!ids.has(l.taskId) || links.has(key)) throw new Error('dangling or duplicate task link')
  links.add(key)
 }
 const reports = new Set<string>()
 for (const r of p.reports) {
  object(r); text(r.id,'report id'); text(r.conclusion,'conclusion'); choice(r.status,['draft','review','accepted'],'report status')
  if (reports.has(r.id) || !Number.isFinite(r.createdAt) || !Array.isArray(r.issues) || r.issues.some(i => typeof i !== 'string' || !i.trim())) throw new Error('invalid report storage')
  object(r.summary); reports.add(r.id)
 }
 if (p.status === 'accepted') complete(p)
 if (p.lastOperation && (typeof p.lastOperation.id !== 'string' || !/^[a-f0-9]{64}$/.test(p.lastOperation.digest) || !Number.isSafeInteger(p.lastOperation.revision) || p.lastOperation.revision > p.revision)) throw new Error('invalid project operation identity')
 validateCoordination(p)
}
function load(file: string, workspace?: string): ProjectStore {
 if (!existsSync(file)) {
  if (!workspace) throw new Error('missing project store')
  return { version: 1, workspace, projects: [] }
 }
 const state = JSON.parse(readFileSync(file,'utf8')) as ProjectStore
 object(state)
 if (state.version !== 1 || typeof state.workspace !== 'string' || (workspace && state.workspace !== workspace) || !Array.isArray(state.projects)) throw new Error('invalid project store')
 const ids = new Set<string>()
 for (const p of state.projects) { validateProject(p,state.workspace); if (ids.has(p.id)) throw new Error('duplicate project id'); ids.add(p.id) }
 return state
}
function location(workspace: string) {
 const requested = text(workspace,'workspace')
 if (!path.isAbsolute(requested)) throw new Error('workspace must be an absolute path')
 const root = canonicalWorkspace(requested); const store = storeFor(root)
 return { root, store, file: path.join(store.dir,'projects.json') }
}

/**
 * Capture one successful Todo write into the plan it belongs to.
 *
 * A plan is identified the way the host itself scopes todos: by session and
 * turn (`turn/start` resets the projection). A real session log shows four
 * writes in one turn for one three-item plan, so keying a project per write
 * duplicated that plan. Two rules, no text similarity:
 *
 * 1. Same session and turn — always the same plan.
 * 2. Otherwise, the title sets are nested (`A ⊆ B` or `B ⊆ A`): the plan was
 *    extended, narrowed, or its statuses changed, so it continues. Wholly
 *    different titles replaced the plan, so a new project opens.
 *
 * Replaying an already-captured call is a no-op. Task ids are preserved across
 * merges so batch links keep pointing at the same task. `revision` counts human
 * mutations only: this mirror follows the agent, and bumping it on every status
 * tick would turn an open task editor into a conflict loop.
 */
export async function captureTodoProject(
 workspace: string, identity: { sessionId: string; turn: number | null; callId: string }, todos: unknown,
): Promise<Project> {
 const sessionId = text(identity.sessionId,'sessionId'); const callId = text(identity.callId,'callId')
 const turn = identity.turn === null ? null : integer(identity.turn,'turn')
 if (!Array.isArray(todos)) throw new Error('todos must be an array')
 const snapshot = todos.map(item => {
  object(item)
  if (typeof item.content !== 'string' || !item.content.trim()) throw new Error('invalid todo content')
  return {content: item.content, status: choice(item.status,['pending','in_progress','completed'] as const,'todo status')}
 })
 const loc=location(workspace)
 return withFileLock(loc.store.dir,()=>{
  const state=load(loc.file,loc.root)
  const mine=state.projects.filter(p=>p.todoSource?.sessionId===sessionId)
  const callsOf=(p: Project) => p.todoSource!.callIds ?? [p.todoSource!.callId]
  const replayed=mine.find(p=>callsOf(p).includes(callId))
  if(replayed) return replayed
  const incoming=new Set(snapshot.map(t=>t.content))
  const newestFirst=[...mine].sort((a,b)=>b.createdAt-a.createdAt || b.id.localeCompare(a.id))
  const target=newestFirst.find(p=>{
   if(p.status==='archived') return false
   const source=p.todoSource!
   if(turn!==null && (source.turn ?? null)===turn) return true
   // An empty set is a subset of everything, so it must not decide: with no
   // titles on one side there is no evidence of continuation.
   if(incoming.size===0) return false
   const known=new Set(source.todos.map(t=>t.content))
   if(known.size===0) return false
   const nested=[...incoming].every(t=>known.has(t)) || [...known].every(t=>incoming.has(t))
   return nested
  })
  const now=Date.now()
  if(target){
   const byTitle=new Map(target.tasks.map(t=>[t.title,t]))
   for(const todo of snapshot){
    const title=todo.content.slice(0,20000)
    const status=todo.status==='in_progress'?'doing':todo.status==='completed'?'done':'pending'
    const found=byTitle.get(title) ?? target.tasks.find(t=>t.title===todo.content)
    if(found){ if (!found.coordination) { found.status=status; found.updatedAt=now } }
    else target.tasks.push({id:randomUUID(),title,note:'',status,archived:false,createdAt:now,updatedAt:now})
   }
   target.todoSource={...target.todoSource!,turn,callId,capturedAt:now,callIds:[...callsOf(target),callId],writes:(target.todoSource!.writes ?? 1)+1,todos:snapshot}
   target.updatedAt=now
   mkdirSync(loc.store.dir,{recursive:true}); atomicWrite(loc.file,JSON.stringify(state))
   return target
  }
  const p: Project={id:randomUUID(), name:`Todo · ${(snapshot[0]?.content ?? '空计划').slice(0,100)}`,workspace:loc.root,status:'active',createdAt:now,updatedAt:now,revision:1,
   tasks:snapshot.map(t=>({id:randomUUID(),title:t.content.slice(0,20000),note:'',status:t.status==='in_progress'?'doing':t.status==='completed'?'done':'pending',archived:false,createdAt:now,updatedAt:now})),links:[],reports:[],
   todoSource:{sessionId,callId,capturedAt:now,turn,callIds:[callId],writes:1,todos:snapshot}}
  state.projects.push(p)
  mkdirSync(loc.store.dir,{recursive:true}); atomicWrite(loc.file,JSON.stringify(state))
  return p
 })
}

export function getProject(workspace: string, projectId: string): Project {
 const loc = location(workspace); const p = load(loc.file,loc.root).projects.find(p => p.id === text(projectId,'projectId'))
 if (!p) throw new Error('project not found')
 return p
}
/** Enumerates only forge private store files, never traverses user workspaces. */
export function listProjects(filter: { workspace?: string; query?: string } = {}): Project[] {
 const query = filter.query === undefined ? '' : optionalText(filter.query,'query').toLocaleLowerCase()
 let projects: Project[]
 if (filter.workspace !== undefined) { const loc = location(filter.workspace); projects = load(loc.file,loc.root).projects }
 else {
  const base = path.join(dataDir(),'snapshots'); projects = []
  if (existsSync(base)) for (const entry of readdirSync(base,{withFileTypes:true})) {
   if (!entry.isDirectory()) continue
   const file = path.join(base,entry.name,'projects.json')
   if (existsSync(file)) projects.push(...load(file).projects)
  }
 }
 return projects.filter(p => !query || `${p.id} ${p.name} ${p.workspace} ${p.tasks.map(t=>t.title).join(' ')}`.toLocaleLowerCase().includes(query)).sort((a,b)=>b.updatedAt-a.updatedAt || a.id.localeCompare(b.id))
}
export function projectBatchMembership(p: Project, batch: LedgerBatch, taskId?: string): 'direct' | 'linked' | undefined {
 if (batch.attribution?.projectId === p.id && (!taskId || batch.attribution.taskId === taskId)) return 'direct'
 if (p.links.some(link => link.batchId === batch.id && (!taskId || link.taskId === taskId))) return 'linked'
 return undefined
}
export function isUnassignedBatch(workspace: string, batch: LedgerBatch): boolean {
 return !batch.attribution && !listProjects({ workspace }).some(p => p.links.some(l => l.batchId === batch.id))
}
/** Explicit attribution is checked under the workspace lock, including at the mutation fence. */
export function validateAttribution(workspace: string, input: { projectId?: unknown; taskId?: unknown }, actor = 'unknown'): BatchAttribution | undefined {
 if (input.projectId === undefined) {
  if (input.taskId !== undefined) throw new Error('taskId requires projectId')
  return undefined
 }
 const projectId = text(input.projectId, 'projectId'), p = getProject(workspace, projectId)
 if (p.status === 'archived') throw new Error('cannot construct in an archived project')
 if (input.taskId === undefined) return { projectId }
 const taskId = text(input.taskId, 'taskId'), task = p.tasks.find(t => t.id === taskId)
 if (!task || task.archived) throw new Error('task not found or archived in project')
 taskWritable(p, task, actor)
 return { projectId, taskId }
}
/** Called under the existing workspace/provider locks, immediately before the synchronous commit. */
export function withTaskClaim<T>(workspace: string, attribution: BatchAttribution | undefined, actor: string, commit: () => T): T {
 validateAttribution(workspace, attribution ?? {}, actor)
 if (!attribution?.taskId) return commit()
 const loc = location(workspace), state = load(loc.file, loc.root), project = state.projects.find(p => p.id === attribution.projectId)!
 const task = project.tasks.find(t => t.id === attribution.taskId)!
 if (!task.coordination || task.coordination.owner) return commit()
 task.coordination.owner = actor; task.coordination.revision++; task.status = 'doing'; task.updatedAt = Date.now()
 project.revision++; project.updatedAt = task.updatedAt
 // A failed/crashed write may leave this explicit claim in place. Ownership is
 // conservative; it is never proof that file changes succeeded. release is explicit.
 atomicWrite(loc.file, JSON.stringify(state))
 return commit()
}
export function coordinationReceipt(workspace: string, attribution?: BatchAttribution) {
 if (!attribution?.taskId) return undefined
 const project = getProject(workspace, attribution.projectId), task = project.tasks.find(t => t.id === attribution.taskId)
 return task?.coordination ? { projectId: project.id, revision: project.revision, taskId: task.id, taskRevision: task.coordination.revision, owner: task.coordination.owner } : undefined
}
function linkedBatches(p: Project): LedgerBatch[] {
 const all = readLedgerTail(storeFor(p.workspace), Number.MAX_SAFE_INTEGER), ids = new Set(all.map(b => b.id))
 if (p.links.some(l => !ids.has(l.batchId))) throw new Error('linked batch no longer exists')
 return all.filter(batch => projectBatchMembership(p, batch))
}
function captureEvidence(p: Project, capturedAt: number): ReportEvidence {
 const store = storeFor(p.workspace), batches = linkedBatches(p), ids = batches.map(b => b.id)
 const history = ids.length ? listRecords(store, { batchIds: ids }) : { records: [], unreadable: 0 }
 if (history.unreadable) throw new Error(`cannot freeze evidence: ${history.unreadable} unreadable verification record(s)`)
 const records = history.records
 return { version: 1, projectRevision: p.revision, capturedAt,
  batches: batches.map(b => ({ id: b.id, actor: b.actor, reason: b.reason, ts: b.ts, membership: projectBatchMembership(p, b)!,
   ...(b.attribution ? { attribution: { ...b.attribution } } : {}),
   taskIds: [...new Set([...(b.attribution?.projectId === p.id && b.attribution.taskId ? [b.attribution.taskId] : []), ...p.links.filter(l => l.batchId === b.id).map(l => l.taskId)])],
   nodes: b.nodes.map((n, i) => ({ node: `b${b.id}:n${i}`, file: n.file, before: n.before, after: n.after })) })),
  verification: records.map(record => { const view = applicabilityOf(record, store.root); return {
   id: record.id, sha256: createHash('sha256').update(JSON.stringify(record)).digest('hex'), batchIds: [...record.batchIds],
   recorded: view.verdict.status, effective: view.effective, applicable: view.applicable, drifted: [...view.drifted], record,
  } }),
 }
}
function overview(p: Project, panel = false): ProjectOverview & { changes?: number; lastActivity?: number } {
 const batches=linkedBatches(p), actors=new Map<string,{batches:number;lineChanges:LineStats}>(), files=new Map<string,{count:number;lineChanges:LineStats}>()
 const lineChanges={...emptyLineStats(),method:'Exact textual line LCS per unique batch node; not semantic contribution; binary/missing/large nodes unavailable'}
 const store=storeFor(p.workspace)
 let changes=0, lastActivity=0
 for(const b of batches) {
  const actor=actors.get(b.actor)??{batches:0,lineChanges:emptyLineStats()};actor.batches++;actors.set(b.actor,actor)
  lastActivity=Math.max(lastActivity,b.ts)
  for(const n of b.nodes) {
   changes++
   const file=files.get(n.file)??{count:0,lineChanges:emptyLineStats()};file.count++;files.set(n.file,file)
   const delta=nodeLineStats(store,n)
   addLineStats(lineChanges,delta);addLineStats(actor.lineChanges,delta);addLineStats(file.lineChanges,delta)
  }
 }
 return {batches:batches.length,tasks:p.tasks.map(({id,title,note,status,archived,coordination})=>({id,title,note,status,archived,...(coordination ? { coordination: structuredClone(coordination) } : {})})),
  actors:[...actors].map(([actor,value])=>({actor,batches:value.batches,...(panel?{lineChanges:value.lineChanges}:{})})),
  files:[...files].map(([file,value])=>({file,count:value.count,...(panel?{lineChanges:value.lineChanges}:{})})),lineChanges,...(panel?{changes,lastActivity}:{}),}
}
export function projectOverview(workspace: string, projectId: string): ProjectOverview { return overview(getProject(workspace,projectId)) }
/** Rich HTTP view; model tools and frozen report schemas retain their compact contract. */
export function projectPanelOverview(workspace: string, projectId: string) { return overview(getProject(workspace,projectId),true) }

/** HTTP/tool shared service. All mutation actions except create require projectId + current revision.
 * Unknown fields fail before IO. Returned records are detached disk snapshots. Human states are not machine checks.
 * Locking shares forge's workspace lock (single host process); each successful mutation replaces one JSON atomically.
 */
const PANEL_AUTHORITY = Symbol('project panel task management')
/** Human panel actions have explicit authority; JSON/tool arguments cannot grant it. */
export function projectPanelTaskAction(input: Record<string, unknown>, sessions: readonly string[]) {
 if (input.action !== 'task_update') throw new Error('panel task action must be task_update')
 if (['claim', 'handoff'].includes(String(input.taskAction)) && typeof input.targetSessionId !== 'string') throw new Error('请选择执行会话')
 if (input.targetSessionId !== undefined && !sessions.includes(String(input.targetSessionId))) throw new Error('请选择此工作区已登记的执行会话')
 return projectAction(input, undefined, 'forge-projects-http', PANEL_AUTHORITY)
}
export async function projectAction(input: unknown, defaultWorkspace?: string, actor = 'unknown', authority?: typeof PANEL_AUTHORITY): Promise<Project | Project[] | ProjectOverview> {
 object(input)
 const action=text(input.action,'action'); const allowed=fields[action]
 if(!allowed) throw new Error(`unknown action: ${action}`)
 for(const key of Object.keys(input)) if(!['action','workspace',...allowed].includes(key)) throw new Error(`unknown field for ${action}: ${key}`)
 const workspace=input.workspace===undefined?defaultWorkspace:text(input.workspace,'workspace')
 if(action==='list') return listProjects({workspace,query:input.query===undefined?undefined:optionalText(input.query,'query')})
 if(!workspace) throw new Error('workspace is required')
 const loc=location(workspace)
 if(action==='get') return getProject(loc.root,text(input.projectId,'projectId'))
 if(action==='overview') return projectOverview(loc.root,text(input.projectId,'projectId'))
 return withFileLock(loc.store.dir,()=>{
  const state=load(loc.file,loc.root); const now=Date.now()
  let p: Project
  if(action==='create') {
   p={id:randomUUID(),name:text(input.name,'name'),workspace:loc.root,status:'active',createdAt:now,updatedAt:now,revision:1,tasks:[],links:[],reports:[]}; state.projects.push(p)
  } else {
   const id=text(input.projectId,'projectId'); const found=state.projects.find(p=>p.id===id)
   if(!found) throw new Error('project not found')
   p=found
   if(integer(input.revision,'revision')!==p.revision) throw new Error(`revision conflict: expected ${p.revision}`)
   if(action==='update') {
    if(input.name===undefined && input.status===undefined) throw new Error('update requires name or status')
    if(input.name!==undefined) p.name=text(input.name,'name')
    if(input.status!==undefined) p.status=choice(input.status,projectStatuses,'status')
   } else if(action==='task_add') {
    p.tasks.push({id:randomUUID(),title:text(input.title,'title'),note:input.note===undefined?'':optionalText(input.note,'note'),status:input.status===undefined?'pending':choice(input.status,taskStatuses,'task status'),archived:false,createdAt:now,updatedAt:now})
    updateCoordination(p, p.tasks.at(-1)!, input, actor, now)
   } else if(action==='report') {
    const status=choice(input.status,['draft','review','accepted'],'report status')
    if(!Array.isArray(input.issues)) throw new Error('issues must be a string array')
    const issues=input.issues.map(i=>text(i,'issue')); const conclusion=text(input.conclusion,'conclusion')
    if(status==='accepted') complete(p)
    p.reports.push({id:randomUUID(),createdAt:now,status,conclusion,issues,summary:overview(p),evidence:captureEvidence(p,now),submittedBy:actor})
    if(status!=='draft') p.status=status
   } else {
    const taskId=text(input.taskId,'taskId'); const task=p.tasks.find(t=>t.id===taskId)
    if(!task) throw new Error('task not found')
    if(action==='task_update') {
     if(['title','status','archived','note','coordinated','dependencies','taskAction'].every(k => input[k]===undefined)) throw new Error('task_update requires a change')
     updateCoordination(p, task, input, actor, now, authority === PANEL_AUTHORITY)
     if(input.note!==undefined) task.note=optionalText(input.note,'note')
     if(input.title!==undefined) task.title=text(input.title,'title')
     if(input.status!==undefined) task.status=choice(input.status,taskStatuses,'task status')
     if(input.archived!==undefined) { if(typeof input.archived!=='boolean') throw new Error('archived must be boolean'); task.archived=input.archived }
     task.updatedAt=now
    } else if(action==='task_delete') {
     if (task.coordination && (input.taskRevision !== task.coordination.revision || task.coordination.owner && task.coordination.owner !== actor)) throw new Error('task deletion requires current taskRevision and ownership')
     p.tasks=p.tasks.filter(t=>t.id!==taskId); p.links=p.links.filter(l=>l.taskId!==taskId)
    } else {
     if (task.coordination?.owner && task.coordination.owner !== actor) throw new Error('task links require the current owner')
     const batchId=integer(input.batchId,'batchId')
     if(!readLedgerTail(loc.store,Number.MAX_SAFE_INTEGER).some(b=>b.id===batchId)) throw new Error('batch not found in project workspace')
     const index=p.links.findIndex(l=>l.taskId===taskId && l.batchId===batchId)
     if(action==='link') { if(index!==-1) throw new Error('batch already linked to task'); p.links.push({taskId,batchId}) }
     else { if(index===-1) throw new Error('link not found'); p.links.splice(index,1) }
    }
   }
   p.revision++; p.updatedAt=now
  }
  const operation = operationFor(loc.root)
  if (operation) p.lastOperation = { ...operation, revision: p.revision }
  validateProject(p,loc.root)
  linkedBatches(p)
  mkdirSync(loc.store.dir,{recursive:true}); atomicWrite(loc.file,JSON.stringify(state))
  return p
 })
}
