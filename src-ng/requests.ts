/** Resolve native targets and keep host observations/locks around the real RPC. */
import path from 'node:path'
import { existsSync } from 'node:fs'
import { resolveWorkdir, withNativeWrite, type ForgeExec } from './exec.ts'
import { resolveLedgerAuthor, type DshLedgerServices } from './ledger-origin.ts'
import { dshAgentIdentity } from '../src/dsh-identity.ts'
import type { Sidecar } from './sidecar.ts'

type ReadContinuation = { root: string; files: string[]; expires: number }
const readContinuations = new WeakMap<Sidecar, Map<string, ReadContinuation>>()

async function recoveryTargets(sidecar: Sidecar, root: string, exec?: ForgeExec): Promise<string[]> {
  const response = await sidecar.run({ method: 'recoveryTargets', root }, exec?.signal)
  const targets = response.value.files
  if (!Array.isArray(targets) || targets.some(file => typeof file !== 'string' || !path.isAbsolute(file))) {
    throw new Error('forge-core returned invalid transaction recovery targets')
  }
  return [...new Set(targets.map(file => path.resolve(file as string)))].sort((left, right) => left.localeCompare(right))
}

async function recoverPending(sidecar: Sidecar, root: string, exec?: ForgeExec): Promise<void> {
  const files = await recoveryTargets(sidecar, root, exec)
  if (!files.length) return
  await exec?.authorizeNativePaths?.(files)
  await withNativeWrite(exec, files, () => sidecar.run({
    method: 'fileops', root, action: 'recover', expectedTargets: files,
  }, exec?.signal))
}

export async function ensureWorkspaceRecovered(sidecar: Sidecar, root: string, exec?: ForgeExec): Promise<void> {
  await recoverPending(sidecar, root, exec)
}

function sourcePath(file: string): string {
  if (existsSync(file)) return file
  const hash = file.lastIndexOf('#')
  return hash > 0 && existsSync(file.slice(0, hash)) ? file.slice(0, hash) : file
}

async function observedRead<T>(exec: ForgeExec | undefined, files: string[], operation: () => Promise<T>): Promise<T> {
  const observations = exec?.beginNativeRead
    ? await Promise.all([...new Set(files)].map(file => exec.beginNativeRead!(file))) : []
  const result = await operation()
  await Promise.all(observations.map(observation => observation.finish()))
  return result
}

function normalizeRollbackRequest(request: Record<string, unknown>): void {
  if (request.method !== 'rollback') return

  if ('batch' in request) throw new Error('rollback uses target as its only selector')

  // Keep the DSH-facing target discriminated by one string. Numeric boundaries
  // are parsed only after the target prefix identifies their meaning.
  const target = typeof request.target === 'string' ? request.target.trim() : ''
  if (target === '') throw new Error('rollback target is required')

  let selection: Record<string, unknown>
  if (target === 'latest') {
    selection = { latest: true }
  } else {
    const batchTarget = /^batch:([1-9]\d*)$/.exec(target)
    const boundaryTarget = /^through:(0|[1-9]\d*)$/.exec(target)
    if (batchTarget) {
      const batch = Number(batchTarget[1])
      if (!Number.isSafeInteger(batch)) throw new Error('batch target must be a positive safe integer')
      selection = { batch }
    } else if (boundaryTarget) {
      const throughBatch = Number(boundaryTarget[1])
      if (!Number.isSafeInteger(throughBatch)) throw new Error('through target must be a nonnegative safe integer')
      selection = { throughBatch }
    } else {
      throw new Error('target must be latest, batch:<positive id>, or through:<id>')
    }
  }

  const reason = typeof request.reason === 'string' ? request.reason.trim() : ''
  if (!reason) throw new Error('reason is required for rollback')

  const mode = request.rollbackMode
  if (mode !== 'preview' && mode !== 'apply') throw new Error('rollbackMode must be preview or apply')
  const planRevision = typeof request.planRevision === 'string' ? request.planRevision.trim() : ''
  if (mode === 'preview' && planRevision !== '') throw new Error('omit planRevision when previewing a rollback')
  if (mode === 'apply' && planRevision === '') throw new Error('apply requires planRevision from a matching preview')

  delete request.target
  delete request.rollbackMode
  delete request.planRevision
  Object.assign(request, selection)
  request.dryRun = mode === 'preview'
  if (mode === 'apply') request.expectedPlan = planRevision
}

export async function runRequest(sidecar: Sidecar, input: Record<string, unknown>, exec?: ForgeExec, ledgerServices: DshLedgerServices = {}) {
  const root = await resolveWorkdir(exec)
  const request: Record<string, unknown> = { ...input, root }
  normalizeRollbackRequest(request)
  if (request.method === 'history' || request.method === 'rollback') {
    const identity = dshAgentIdentity(exec?.agent)
    if (!identity) throw new Error('an active DSH Agent session is required for ledger history and rollback')
    request.rootSessionId = identity.rootSessionId
  }
  for (const key of ['path', 'destination']) {
    if (key === 'path' && request.method === 'rollback') continue
    if (typeof request[key] === 'string') request[key] = path.resolve(root, request[key])
  }
  if (Array.isArray(request.files)) request.files = request.files.map(file => {
    if (typeof file === 'string') return path.resolve(root, file)
    if (file && typeof file === 'object' && typeof file.path === 'string') return { ...file, path: path.resolve(root, file.path) }
    return file
  })
  const ledgerMutation = request.method === 'edit' && request.dryRun !== true
    || request.method === 'fileops' && ['copy', 'create', 'remove', 'move', 'copy_code', 'move_code'].includes(String(request.action))
    || request.method === 'rollback' && request.dryRun === false
  const ticketPreview = request.method === 'edit' && request.dryRun === true && typeof request.ticket === 'string'
  if (ledgerMutation || ticketPreview) {
    const author = resolveLedgerAuthor(exec, request.teamTaskId, ledgerServices)
    request.actor = author.actor
    if (author.dsh) request.dsh = author.dsh
    else delete request.dsh
  }
  const initialActor = request.actor
  const teamTaskId = request.teamTaskId
  const runMutation = () => {
    if (ledgerMutation) {
      const current = resolveLedgerAuthor(exec, teamTaskId, ledgerServices)
      if (current.actor !== initialActor) throw new Error('DSH Agent identity changed before the Forge write')
      request.actor = current.actor
      if (current.dsh) request.dsh = current.dsh
      else delete request.dsh
    }
    return run()
  }
  if (request.method === 'edit' || request.method === 'fileops' || request.method === 'rollback') {
    delete request.teamTaskId
  }
  const run = () => sidecar.run(request, exec?.signal)
  const explicitRecovery = request.method === 'fileops' && request.action === 'recover'
  if (!explicitRecovery) await ensureWorkspaceRecovered(sidecar, root, exec)
  if (request.method === 'read') {
    const continuations = readContinuations.get(sidecar) ?? new Map<string, ReadContinuation>()
    readContinuations.set(sidecar, continuations)
    for (const [cursor, state] of continuations) if (state.expires <= Date.now()) continuations.delete(cursor)
    const cursor = typeof request.cursor === 'string' ? request.cursor : undefined
    const prior = cursor ? continuations.get(cursor) : undefined
    if (cursor && (!prior || prior.root !== root)) throw new Error('read cursor context expired or workspace changed; restart with files')
    const files = prior?.files ?? (Array.isArray(request.files)
      ? request.files.map(file => file?.path).filter((file): file is string => typeof file === 'string')
      : typeof request.path === 'string' ? [sourcePath(request.path)] : [])
    const observations = exec?.beginNativeRead
      ? await Promise.all([...new Set(files)].map(file => exec.beginNativeRead!(file))) : []
    const response = await run()
    if (cursor) continuations.delete(cursor)
    if (typeof response.value.nextCursor === 'string') {
      continuations.set(response.value.nextCursor, { root, files, expires: Date.now() + 30 * 60_000 })
      if (continuations.size > 128) continuations.delete(continuations.keys().next().value!)
    }
    const successful = Array.isArray(request.files) || cursor
      ? new Set((Array.isArray(response.value.items) ? response.value.items : [])
        .filter(item => item && typeof item === 'object' && !item.error && typeof item.path === 'string')
        .map(item => path.resolve(root, item.path))) : undefined
    await Promise.all(observations.filter(observation => !successful || successful.has(observation.path))
      .map(observation => observation.finish()))
    return response
  }
  let writes: string[] | undefined
  if (request.method === 'edit') {
    if (typeof request.pattern === 'string') {
      const targetRequest = { ...request, method: 'replaceTargets' }
      const targets = await sidecar.run(targetRequest, exec?.signal)
      writes = (targets.value.files as string[]).map(file => path.resolve(root, file))
      request.expectedPlan = targets.value.planRevision
      if (request.dryRun === true) return observedRead(exec, writes, run)
      // The first scan discovers targets; the observed scan pins their provider
      // versions before write-intent. The engine rechecks the same plan in locks.
      await observedRead(exec, writes, () => sidecar.run({ ...targetRequest, expectedPlan: request.expectedPlan }, exec?.signal))
    } else if (typeof request.ticket === 'string') {
      const targets = await sidecar.run({ method: 'writeTargets', root, ticket: request.ticket }, exec?.signal)
      writes = (targets.value.files as string[]).map(file => path.resolve(root, file))
    } else {
      writes = Array.isArray(request.files)
        ? request.files.map(file => file?.path).filter((file): file is string => typeof file === 'string')
        : typeof request.path === 'string' ? [request.path] : []
    }
    if (request.dryRun === true) return observedRead(exec, writes, run)
  } else if (request.method === 'fileops') {
    if (request.action === 'recover') {
      const files = await recoveryTargets(sidecar, root, exec)
      await exec?.authorizeNativePaths?.(files)
      return withNativeWrite(exec, files, () => sidecar.run({ ...request, expectedTargets: files }, exec?.signal))
    }
    const sources = typeof request.path === 'string' ? [request.path] : []
    if (request.action === 'stat') return observedRead(exec, sources, run)
    if (request.action === 'copy') {
      const destinations = typeof request.destination === 'string' ? [request.destination] : []
      return observedRead(exec, sources, () => withNativeWrite(exec, destinations, runMutation))
    }
    if (request.action === 'copy_code' || request.action === 'move_code') {
      const files = [request.path, request.destination].filter((file): file is string => typeof file === 'string')
      return observedRead(exec, files, () => withNativeWrite(exec, files, runMutation))
    }
    writes = [request.path, request.action === 'move' ? request.destination : undefined]
      .filter((file): file is string => typeof file === 'string')
  } else if (request.method === 'rollback' && request.dryRun === false) {
    const expectedPlan = request.expectedPlan
    const plan = await sidecar.run({ ...request, dryRun: true }, exec?.signal)
    if (plan.value.planRevision !== expectedPlan) throw new Error('rollback plan changed since preview; preview it again before applying')
    const items = plan.value.items as Array<{ file: string; action: string }>
    writes = items.filter(item => item.action !== 'skip').map(item => path.resolve(root, item.file))
    request.expectedPlan = expectedPlan
    if (typeof request.revision === 'string') {
      request.revisionGuard = writes.map(file => ({ path: file, sha256: request.revision }))
      delete request.revision
    }
  }
  return writes === undefined ? run() : withNativeWrite(exec, writes, runMutation)
}
