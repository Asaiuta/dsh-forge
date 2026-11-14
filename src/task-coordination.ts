/** Optional per-task ownership. Daily mirrored Todos remain unmanaged by default. */
import type { Project, ProjectTask } from './projects.ts'
export interface TaskCoordination {
  revision: number; owner: string | null; dependencies: string[]
  evidence?: { summary: string; check: string; recordedBy: string; recordedAt: number; kind: 'reported' }
  handoff?: { from: string; to: string; reason: string; at: number; by?: string }
}
function label(value: unknown, name: string, max = 2000): string {
  if (typeof value !== 'string' || !value.trim() || value.length > max) throw new Error(`${name} requires nonempty text (max ${max})`)
  return value.trim()
}
export function identified(actor: string): string {
  if (!actor || actor === 'unknown') throw new Error('coordinated tasks require an identified session')
  return label(actor, 'session id', 200)
}
export function taskReady(project: Project, task: ProjectTask) {
  for (const id of task.coordination?.dependencies ?? []) {
    const dependency = project.tasks.find(t => t.id === id)
    if (!dependency || dependency.status !== 'done' || !dependency.coordination?.evidence) throw new Error(`dependency ${id} requires completion evidence`)
  }
}
export function taskWritable(project: Project, task: ProjectTask, actor: string) {
  const state = task.coordination
  if (!state) return
  identified(actor)
  if (!['pending', 'doing'].includes(task.status)) throw new Error('coordinated task must be pending or doing for construction')
  if (state.owner && state.owner !== actor) throw new Error(`task owned by ${state.owner}; use task_update taskAction=handoff with expectedOwner and taskRevision`)
  taskReady(project, task)
}
export function validateCoordination(project: Project) {
  const visiting = new Set<string>(), visited = new Set<string>()
  const visit = (task: ProjectTask) => {
    if (visiting.has(task.id)) throw new Error('task dependency cycle')
    if (visited.has(task.id)) return
    visiting.add(task.id)
    const state = task.coordination
    if (state) {
      if (!Number.isSafeInteger(state.revision) || state.revision < 1 || !(state.owner === null || typeof state.owner === 'string' && state.owner.length > 0 && state.owner.length <= 200)
        || !Array.isArray(state.dependencies) || state.dependencies.length > 200 || new Set(state.dependencies).size !== state.dependencies.length) throw new Error('invalid task coordination storage')
      if (state.evidence) { label(state.evidence.summary, 'evidence summary'); label(state.evidence.check, 'evidence check'); if (state.evidence.kind !== 'reported' || !Number.isFinite(state.evidence.recordedAt)) throw new Error('invalid completion evidence') }
      if (task.status === 'done' && !state.evidence) throw new Error('coordinated completion requires evidence')
      for (const id of state.dependencies) {
        const dependency = project.tasks.find(t => t.id === id)
        if (!dependency?.coordination) throw new Error('dependencies must name coordinated tasks in the same project')
        visit(dependency)
      }
    }
    visiting.delete(task.id); visited.add(task.id)
  }
  project.tasks.forEach(visit)
  for (const task of project.tasks) if (task.coordination && ['doing', 'done'].includes(task.status)) taskReady(project, task)
}
export function updateCoordination(project: Project, task: ProjectTask, args: Record<string, unknown>, actor: string, now: number, manager = false) {
  const wasCoordinated = !!task.coordination
  if (args.coordinated !== undefined) {
    if (args.coordinated !== true) throw new Error('coordinated accepts true only; ownership history cannot be silently removed')
    if (!task.coordination) {
      identified(actor)
      if (!['pending', 'doing'].includes(task.status)) throw new Error('enable coordination on a pending or doing task')
      task.coordination = { revision: 1, owner: task.status === 'doing' ? manager ? label(args.targetSessionId, 'targetSessionId', 200) : actor : null, dependencies: [] }
    }
  }
  const state = task.coordination
  if (!state) {
    if (['taskAction', 'taskRevision', 'dependencies', 'expectedOwner', 'targetSessionId', 'evidence', 'nextTaskId', 'nextTaskRevision'].some(k => args[k] !== undefined)) throw new Error('coordination parameters require coordinated=true or an already coordinated task')
    return
  }
  identified(actor)
  if (wasCoordinated && args.taskRevision !== state.revision) throw new Error(`task revision conflict: expected ${state.revision}`)
  if (args.status !== undefined && (wasCoordinated || args.action === 'task_update')) throw new Error('coordinated status changes use taskAction')
  const action = args.taskAction
  if (action !== undefined && !['claim', 'handoff', 'release', 'complete', 'advance'].includes(String(action))) throw new Error('invalid taskAction')
  if (!manager && state.owner && state.owner !== actor && action !== 'handoff') throw new Error(`task owned by ${state.owner}`)
  if (args.dependencies !== undefined) {
    if (!Array.isArray(args.dependencies) || args.dependencies.length > 200 || args.dependencies.some(id => typeof id !== 'string')) throw new Error('dependencies must be at most 200 task IDs')
    state.dependencies = [...new Set(args.dependencies as string[])]
  }
  for (const [key, actions] of Object.entries({ expectedOwner: ['handoff'], targetSessionId: ['handoff'], evidence: ['complete', 'advance'], nextTaskId: ['advance'], nextTaskRevision: ['advance'], reason: ['handoff', 'release'] })) {
    if (manager && key === 'targetSessionId' && (action === 'claim' || !wasCoordinated)) continue
    if (args[key] !== undefined && !actions.includes(String(action))) throw new Error(`${key} is not used by this taskAction`)
  }
  if (action === 'claim') { const owner = manager ? label(args.targetSessionId, 'targetSessionId', 200) : actor; taskWritable(project, task, owner); state.owner = owner; task.status = 'doing' }
  if (action === 'handoff') {
    if (!state.owner || args.expectedOwner !== state.owner) throw new Error('expectedOwner does not match the current task owner')
    const target = args.targetSessionId === undefined ? actor : label(args.targetSessionId, 'targetSessionId', 200)
    if (!manager && actor !== state.owner && actor !== target) throw new Error('handoff must be performed by the owner or recipient')
    if (target === state.owner) throw new Error('handoff recipient is already the owner')
    if (task.status !== 'doing') throw new Error('handoff requires a doing task')
    state.handoff = { from: state.owner, to: target, reason: label(args.reason, 'handoff reason'), at: now, ...(manager ? { by: actor } : {}) }
    state.owner = target
  }
  if (action === 'release') {
    if (!state.owner || !manager && state.owner !== actor) throw new Error('only the owner can release a task')
    label(args.reason, 'release reason'); state.owner = null; task.status = 'pending'
  }
  if (action === 'complete' || action === 'advance') {
    if (!state.owner || !manager && state.owner !== actor || task.status !== 'doing') throw new Error('complete requires the current doing task owner')
    const nextOwner = state.owner
    taskReady(project, task)
    const evidence = args.evidence as Record<string, unknown> | undefined
    if (!evidence || typeof evidence !== 'object' || Array.isArray(evidence) || Object.keys(evidence).some(k => !['summary', 'check'].includes(k))) throw new Error('evidence requires summary and check')
    state.evidence = { summary: label(evidence.summary, 'evidence summary'), check: label(evidence.check, 'evidence check'), recordedBy: actor, recordedAt: now, kind: 'reported' }
    task.status = 'done'; state.owner = null
    if (action === 'advance') {
      const next = project.tasks.find(t => t.id === args.nextTaskId)
      if (!next?.coordination || next.id === task.id || next.archived) throw new Error('nextTaskId must name another active coordinated task')
      if (args.nextTaskRevision !== next.coordination.revision) throw new Error(`next task revision conflict: expected ${next.coordination.revision}`)
      taskWritable(project, next, nextOwner); next.coordination.owner = nextOwner; next.status = 'doing'; next.coordination.revision++; next.updatedAt = now
    }
  }
  if (wasCoordinated) state.revision++
  validateCoordination(project)
}
