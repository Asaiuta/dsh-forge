/** Thin host bridge around forge-core: sandbox fences, observations, locks, and revScope. */
import path from 'node:path'
import { resolveOptionalWorkdir, resolveWorkdir, withNativeWrite, type ForgeExec } from './exec.ts'
import { resolveLedgerAuthor, type DshLedgerServices } from './ledger-origin.ts'
import { prepareQueryGitDiff, type GitDiffRequest } from './query-git-diff.ts'
import { renderBashOutput, type BashOutputRequest, type BashOutputStore } from './tools-bash.ts'
import { dshAgentIdentity, dshAgentService } from '../src/dsh-identity.ts'
import type { Sidecar, SidecarResponse } from '../src/sidecar.ts'

export interface ForgeRpcResponse {
  v: 2
  rendered: string
  value: Record<string, unknown>
}

function normalizeResponse(res: SidecarResponse): ForgeRpcResponse {
  const value = (res.value && typeof res.value === 'object' ? res.value : {}) as Record<string, unknown>
  const rendered = typeof res.rendered === 'string' ? res.rendered : JSON.stringify(value)
  return { v: 2, rendered, value }
}

const agentScopes = new WeakMap<object, { session: unknown; sessionId: string; scope: string }>()
let scopeSeq = 0

/** Stable opaque scope token per (agent, session) passed to Rust RevisionTable. */
export function revScopeOf(exec?: ForgeExec): string {
  const agent = exec?.agent
  const session = agent?.session
  if (!agent || !session) return ''
  const existing = agentScopes.get(agent)
  const sessionId = session.header?.id ?? ''
  if (existing && existing.session === session && existing.sessionId === sessionId) return existing.scope
  const scope = `${sessionId}:a${++scopeSeq}`
  agentScopes.set(agent, { session, sessionId, scope })
  return scope
}

export function forgetRevisionsForAgent(sidecar: Sidecar, agent: NonNullable<ForgeExec['agent']>): void {
  const existing = agentScopes.get(agent)
  if (!existing) return
  agentScopes.delete(agent)
  void sidecar.run({ method: 'forgetRevisions', revScope: existing.scope }).catch(() => undefined)
}

function activeSandboxMode(exec?: ForgeExec): ForgeExec['sandboxMode'] {
  if (exec?.sandboxMode) return exec.sandboxMode
  try {
    const fs = exec?.agent?.ctx?.get('fs') as { sandboxMode?: unknown } | undefined
    if (fs?.sandboxMode === undefined) return undefined
    const policy = exec?.agent?.ctx?.get('sandboxPolicy') as { resolve?(req: { session?: unknown }): { mode?: ForgeExec['sandboxMode'] } } | undefined
    return policy?.resolve?.({ session: exec?.agent?.session })?.mode
      ?? (fs.sandboxMode === 'read-only' || fs.sandboxMode === 'workspace-write' || fs.sandboxMode === 'danger-full-access'
        ? fs.sandboxMode : undefined)
  } catch {
    return undefined
  }
}

function providerPath(root: string, raw: string): string {
  const file = path.resolve(root, raw)
  if (process.platform !== 'win32') return file
  if (file.startsWith('\\\\?\\UNC\\')) return '\\\\' + file.slice(8)
  if (file.startsWith('\\\\?\\') && /^[a-z]:/i.test(file.slice(4))) return file.slice(4)
  return file
}

async function recoveryTargets(sidecar: Sidecar, root: string, exec?: ForgeExec): Promise<string[]> {
  const response = await sidecar.run({ method: 'recoveryTargets', root }, exec?.signal)
  const targets = response.value.files
  if (!Array.isArray(targets) || targets.some(file => typeof file !== 'string' || !path.isAbsolute(file))) {
    throw new Error('forge-core returned invalid transaction recovery targets')
  }
  return [...new Set(targets.map(file => path.resolve(file as string)))].sort((left, right) => left.localeCompare(right))
}

export async function ensureWorkspaceRecovered(sidecar: Sidecar, root: string, exec?: ForgeExec): Promise<void> {
  const files = await recoveryTargets(sidecar, root, exec)
  if (!files.length) return
  if (activeSandboxMode(exec) === 'read-only') {
    throw new Error(
      `Forge found ${files.length} pending transaction recovery target(s) in read-only mode. Switch to a writable sandbox mode and run forge_ops recover() before continuing.`,
    )
  }
  await exec?.authorizeNativePaths?.(files)
  await withNativeWrite(exec, files, () => sidecar.run({
    method: 'fileops', root, action: 'recover', expectedTargets: files,
  }, exec?.signal), { skipWriteIntent: true })
}

async function observedRead<T>(exec: ForgeExec | undefined, files: readonly string[], operation: () => Promise<T>): Promise<T> {
  const unique = [...new Set(files)]
  const observations = exec?.beginNativeRead
    ? await Promise.all(unique.map(file => exec.beginNativeRead!(file))) : []
  const result = await operation()
  await Promise.all(observations.map(observation => observation.finish()))
  return result
}

async function verifyObservedChecks(
  sidecar: Sidecar,
  root: string,
  checks: unknown,
  exec?: ForgeExec,
): Promise<void> {
  if (!exec?.beginNativeRead || !Array.isArray(checks) || !checks.length) return
  const valid = checks.filter((c): c is { path: string; sha256: string } =>
    Boolean(c && typeof c === 'object' && typeof (c as Record<string, unknown>).path === 'string'
      && typeof (c as Record<string, unknown>).sha256 === 'string'))
  if (!valid.length) return
  const normalized = valid.map(c => ({ path: providerPath(root, c.path), sha256: c.sha256 }))
  const files = normalized.map(c => c.path)
  await observedRead(exec, files, async () => {
    const checked = await sidecar.run({ method: 'guard', root, checks: normalized }, exec.signal)
    if (checked.value.ok !== true) throw new Error('source file changed before host observation; retry the operation')
  })
}

async function attachProjectDiagnostics(
  request: Record<string, unknown>,
  response: ForgeRpcResponse,
  exec?: ForgeExec,
): Promise<ForgeRpcResponse> {
  if (!exec?.projectDiagnostics) return response
  try {
    await exec.projectDiagnostics(request, response, exec)
  } catch (error) {
    const detail = (error instanceof Error ? error.message : String(error)).replace(/[\r\n]/g, ' ').slice(0, 220)
    const note = `Project diagnostics failed: ${detail}`
    const value = response.value
    if (value && typeof value === 'object') {
      const notes = Array.isArray(value.notes) ? value.notes : (value.notes = [])
      notes.push(note)
      if (request.method === 'query') response.rendered = JSON.stringify(value)
      else response.rendered += '\n' + note
    }
  }
  return response
}

/** Pure read-only forge_query execution over Rust DSL. */
export async function runQueryRequest(
  sidecar: Sidecar,
  dsl: string,
  exec?: ForgeExec,
  getHostService?: (name: string) => unknown,
  bashOutputs?: BashOutputStore,
): Promise<ForgeRpcResponse> {
  // Only a host slice can succeed without a session directory. Never substitute process.cwd() for an agent.
  const root = await resolveOptionalWorkdir(exec)
  // Rust checks journal presence and publication generation around the read.
  // Even recoveryTargets can take a writer lock; never request it on this path.
  const revScope = revScopeOf(exec)
  const identity = dshAgentIdentity(exec?.agent)
  const baseRequest: Record<string, unknown> = {
    method: 'query',
    root,
    dsl,
    ...(revScope ? { revScope } : {}),
    ...(identity?.rootSessionId ? { rootSessionId: identity.rootSessionId } : {}),
  }

  let response = normalizeResponse(await sidecar.run(baseRequest, exec?.signal))
  if (Object.hasOwn(response.value, 'needsBashOutput')) {
    if (!bashOutputs) throw new Error('no captured Bash output store is available')
    const args = response.value.needsBashOutput as BashOutputRequest
    const slice = bashOutputs.read(args, exec?.agent)
    return {
      v: 2,
      rendered: renderBashOutput(args, slice)[0].text,
      value: {
        items: [slice],
        count: 1,
        complete: slice.outputComplete !== false,
        notes: [],
        sources: [{
          op: 'bashOutput',
          direct: true,
          outputRef: slice.outputRef,
          stream: slice.outputStream,
          offset: slice.outputOffset,
          nextOffset: slice.outputNextOffset,
          complete: slice.outputComplete,
        }],
      },
    }
  }
  if (!root) throw new Error('forge: session working directory is unavailable')
  if (Object.hasOwn(response.value, 'needsGitDiff')) {
    const requests = response.value.needsGitDiff as GitDiffRequest[]
    if (!Array.isArray(requests) || !requests.length) throw new Error('forge-core returned an invalid Git snapshot request')
    const indices = new Set<number>()
    for (const spec of requests) {
      if (!Number.isSafeInteger(spec?.stepIndex) || spec.stepIndex < 0 || indices.has(spec.stepIndex)) {
        throw new Error('forge-core returned an invalid or duplicate Git snapshot step index')
      }
      indices.add(spec.stepIndex)
    }
    const gitDiffs: Record<number, Record<string, unknown>> = {}
    for (const spec of requests) {
      gitDiffs[spec.stepIndex] = await prepareQueryGitDiff(root, spec, exec, getHostService)
    }
    response = normalizeResponse(await sidecar.run({ ...baseRequest, gitDiffs }, exec?.signal))
    if (Object.hasOwn(response.value, 'needsGitDiff')) throw new Error('forge-core did not accept the Git snapshot')
  }

  const observed = response.value._observedFiles
  if ('_observedFiles' in response.value) delete response.value._observedFiles
  if (observed) await verifyObservedChecks(sidecar, root, observed, exec)

  return attachProjectDiagnostics(baseRequest, response, exec)
}

/** Structured multi-file edit execution (`forge_edit`). */
export async function runEditRequest(
  sidecar: Sidecar,
  input: Record<string, unknown>,
  exec?: ForgeExec,
  ledgerServices: DshLedgerServices = {},
): Promise<ForgeRpcResponse> {
  const root = await resolveWorkdir(exec)
  const dryRun = input.dryRun === true
  if (!dryRun) await ensureWorkspaceRecovered(sidecar, root, exec)
  const revScope = revScopeOf(exec)
  const request: Record<string, unknown> = {
    ...input,
    method: 'edit',
    root,
    ...(revScope ? { revScope } : {}),
  }
  if (Array.isArray(request.files)) {
    request.files = request.files.map(file =>
      file && typeof file === 'object' && typeof (file as Record<string, unknown>).path === 'string'
        ? { ...(file as Record<string, unknown>), path: providerPath(root, (file as Record<string, unknown>).path as string) }
        : file,
    )
  }
  const hasReason = typeof request.reason === 'string' && request.reason.trim().length > 0
  const stageCapsule = !dryRun && !hasReason
  const author = dryRun ? undefined : resolveLedgerAuthor(exec, request.teamTaskId, ledgerServices)
  if (author) request.actor = author.actor
  else delete request.actor
  if (author?.dsh) request.dsh = author.dsh
  else delete request.dsh
  const initialActor = request.actor
  const teamTaskId = request.teamTaskId
  delete request.teamTaskId

  const files = Array.isArray(request.files)
    ? request.files.map(f => (f as Record<string, unknown>)?.path).filter((p): p is string => typeof p === 'string')
    : []

  let response: ForgeRpcResponse
  if (dryRun || stageCapsule) {
    response = normalizeResponse(await observedRead(exec, files, () => sidecar.run(request, exec?.signal)))
  } else {
    response = normalizeResponse(await withNativeWrite(exec, files, () => {
      const current = resolveLedgerAuthor(exec, teamTaskId, ledgerServices)
      if (current.actor !== initialActor) throw new Error('DSH Agent identity changed before the Forge write')
      request.actor = current.actor
      if (current.dsh) request.dsh = current.dsh
      else delete request.dsh
      return sidecar.run(request, exec?.signal)
    }))
  }
  return attachProjectDiagnostics(request, response, exec)
}

/** Two-phase host-fenced short-command execution (`forge_ops`). */
export async function runOpsRequest(
  sidecar: Sidecar,
  cmd: string,
  exec?: ForgeExec,
  ledgerServices: DshLedgerServices = {},
): Promise<ForgeRpcResponse> {
  const root = await resolveWorkdir(exec)
  const revScope = revScopeOf(exec)
  const identity = dshAgentIdentity(exec?.agent)
  const teams = dshAgentService<DshLedgerServices['agentTeams']>(exec?.agent, 'agentTeams') ?? ledgerServices.agentTeams
  // Only Team sessions need the parsed selector before planning. Never guess it
  // from quoted DSL strings such as replacement text or nested queries.
  const selectedTask = exec?.agent && teams?.isEnabled(exec.agent)
    ? (await sidecar.run({ method: 'opsPlan', root, dsl: cmd, taskOnly: true }, exec.signal)).value.teamTaskId
    : undefined
  const author = resolveLedgerAuthor(exec, selectedTask, ledgerServices)
  const isRecover = /^\s*recover\s*\(/.test(cmd)
  if (!isRecover) await ensureWorkspaceRecovered(sidecar, root, exec)

  const planResp = await sidecar.run({
    method: 'opsPlan',
    root,
    dsl: cmd,
    actor: author.actor,
    ...(author.dsh ? { dsh: author.dsh } : {}),
    ...(revScope ? { revScope } : {}),
    ...(identity?.rootSessionId ? { rootSessionId: identity.rootSessionId } : {}),
  }, exec?.signal)
  const plan = planResp.value

  if (plan.observeChecks) {
    await verifyObservedChecks(sidecar, root, plan.observeChecks, exec)
  }

  if (plan.done === true) {
    return {
      v: 2,
      value: (plan.value ?? {}) as Record<string, unknown>,
      rendered: typeof plan.rendered === 'string' ? plan.rendered : JSON.stringify(plan.value ?? {}),
    }
  }

  const planId = plan.planId
  if (typeof planId !== 'string' || !planId) {
    throw new Error('forge-core returned invalid ops planId')
  }
  const teamTaskId = typeof plan.teamTaskId === 'string' ? plan.teamTaskId : author.dsh?.task?.id
  // Re-resolve author with teamTaskId when supplied inside the ops command.
  const initialAuthor = resolveLedgerAuthor(exec, teamTaskId, ledgerServices)
  const readTargets = Array.isArray(plan.readTargets)
    ? (plan.readTargets as string[]).map(f => providerPath(root, f)) : []
  const writeTargets = Array.isArray(plan.writeTargets)
    ? (plan.writeTargets as string[]).map(f => providerPath(root, f)) : []
  const skipWriteIntent = plan.skipWriteIntent === true

  if (plan.kind === 'recover' && writeTargets.length > 0 && activeSandboxMode(exec) === 'read-only') {
    throw new Error(
      `Forge found ${writeTargets.length} pending transaction recovery target(s) in read-only mode. Switch to a writable sandbox mode before running recovery.`,
    )
  }
  if (plan.kind === 'recover' && writeTargets.length > 0) {
    await exec?.authorizeNativePaths?.(writeTargets)
  }

  if (plan.replaceGuardReq && typeof plan.replaceGuardReq === 'object' && readTargets.length > 0) {
    await observedRead(exec, readTargets, () =>
      sidecar.run(plan.replaceGuardReq as Record<string, unknown>, exec?.signal))
  }

  const commitRequest = (): Record<string, unknown> => {
    const current = resolveLedgerAuthor(exec, teamTaskId, ledgerServices)
    if (current.actor !== initialAuthor.actor) throw new Error('DSH Agent identity changed before the Forge write')
    return {
      method: 'opsCommit',
      root,
      planId,
      actor: current.actor,
      ...(current.dsh ? { dsh: current.dsh } : {}),
      ...(revScope ? { revScope } : {}),
    }
  }

  let response: ForgeRpcResponse
  const execCommit = async () => normalizeResponse(await sidecar.run(commitRequest(), exec?.signal))

  if (writeTargets.length === 0) {
    response = readTargets.length > 0
      ? await observedRead(exec, readTargets, execCommit)
      : await execCommit()
  } else if (readTargets.length > 0 && plan.kind === 'copy') {
    response = await observedRead(exec, readTargets, () =>
      withNativeWrite(exec, writeTargets, execCommit, { skipWriteIntent }))
  } else {
    response = await withNativeWrite(exec, writeTargets, execCommit, { skipWriteIntent })
  }

  return attachProjectDiagnostics({ method: 'opsCommit', root }, response, exec)
}
