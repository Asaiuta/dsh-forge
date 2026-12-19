import type { ForgeExec } from './exec.ts'
import { dshAgentIdentity, dshAgentService } from '../src/dsh-identity.ts'

interface DshTeamTaskView {
  id: string
  revision: number
  subject: string
  status: string
  ownerId?: string
}

export interface DshLedgerServices {
  agentTeams?: {
    isEnabled(caller: unknown): boolean
    listTasks(caller: unknown): DshTeamTaskView[]
    getTask(caller: unknown, id: string): DshTeamTaskView
  }
}

export interface DshLedgerTask {
  id: string
  revision: number
  subject: string
  ownerId: string
}

export interface DshLedgerOrigin {
  sessionId: string
  agentId: string
  rootSessionId: string
  agentName: string
  parentAgentName?: string
  teamId?: string
  task?: DshLedgerTask
}

export interface LedgerAuthor {
  actor: string
  dsh?: DshLedgerOrigin
}

function taskAttribution(task: DshTeamTaskView, agentId: string): DshLedgerTask {
  if (task.status !== 'in_progress' || task.ownerId !== agentId) {
    throw new Error(`DSH Team task ${task.id} must be in progress and owned by the current Agent`)
  }
  if (!Number.isSafeInteger(task.revision) || task.revision < 1 || !task.subject.trim()) {
    throw new Error(`DSH Team task ${task.id} has invalid current state`)
  }
  return { id: task.id, revision: task.revision, subject: task.subject, ownerId: task.ownerId }
}

/** Resolve actor and current DSH Team ownership at the actual mutation boundary. */
export function resolveLedgerAuthor(
  exec: ForgeExec | undefined,
  teamTaskId: unknown,
  services: DshLedgerServices = {},
): LedgerAuthor {
  const agent = exec?.agent
  const identity = dshAgentIdentity(agent)
  const sessionId = agent?.session?.header?.id
  const agentId = agent?.id
  const actor = sessionId || agentId || 'unknown'
  if (!identity || !agent || !sessionId || !agentId) return { actor }

  const dsh: DshLedgerOrigin = {
    sessionId,
    agentId,
    rootSessionId: identity.rootSessionId,
    agentName: identity.agentName,
    ...(identity.parentAgentName ? { parentAgentName: identity.parentAgentName } : {}),
    teamId: identity.rootAgentId,
  }

  const selectedTaskId = typeof teamTaskId === 'string' ? teamTaskId.trim() : ''
  if (selectedTaskId) {
    const teams = dshAgentService<DshLedgerServices['agentTeams']>(agent, 'agentTeams') ?? services.agentTeams
    if (!teams) throw new Error('DSH Team task attribution is unavailable in this session')
    if (!teams.isEnabled(agent)) throw new Error('DSH Team mode is disabled for this Agent tree')
    dsh.task = taskAttribution(teams.getTask(agent, selectedTaskId), agentId)
  } else {
    const teams = dshAgentService<DshLedgerServices['agentTeams']>(agent, 'agentTeams') ?? services.agentTeams
    if (!teams?.isEnabled(agent)) return { actor, dsh }
    const ownedTasks = teams.listTasks(agent)
      .filter(task => task.status === 'in_progress' && task.ownerId === agentId)
    if (ownedTasks.length > 1) {
      throw new Error(`multiple active DSH Team tasks are owned by this Agent; pass teamTaskId from ${ownedTasks.map(task => task.id).join(', ')}`)
    }
    if (ownedTasks.length === 1) dsh.task = taskAttribution(ownedTasks[0], agentId)
  }

  return { actor, dsh }
}
