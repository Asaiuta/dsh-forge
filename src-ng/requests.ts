/** Resolve native targets and keep host observations/locks around the real RPC. */
import path from 'node:path'
import { existsSync, statSync } from 'node:fs'
import { resolveWorkdir, withNativeWrite, type ForgeExec } from './exec.ts'
import { resolveLedgerAuthor, type DshLedgerServices } from './ledger-origin.ts'
import { diffTarget, prepareQueryGitDiff } from './query-git-diff.ts'
import { dshAgentIdentity } from '../src/dsh-identity.ts'
import { isProjectWrite, type Sidecar } from '../src/sidecar.ts'
import { GRAPH_OPS, TRANSFORM_OPS } from './query-dsl.ts'
import { revisionRefs } from './revision-refs.ts'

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

// Rust canonicalize() can add an extended-length Windows prefix. DSH must
// lock the same provider key that was observed for the original workspace path.
function providerPath(root: string, raw: string): string {
  const file = path.resolve(root, raw)
  if (process.platform !== 'win32') return file
  if (file.startsWith('\\\\?\\UNC\\')) return '\\\\' + file.slice(8)
  if (file.startsWith('\\\\?\\') && /^[a-z]:/i.test(file.slice(4))) return file.slice(4)
  return file
}

function sourcePath(root: string, name: string, target: boolean): string {
  const file = providerPath(root, name.trim())
  if (existsSync(file)) return file
  if (target) {
    const stripped = file.replace(/:(?:(?:head|tail):\d+|\d+(?:-\d+)?)$/, '')
    if (stripped !== file && existsSync(stripped)) return stripped
  }
  const hash = file.lastIndexOf('#')
  if (hash > 0 && existsSync(file.slice(0, hash))) return file.slice(0, hash)
  return target ? file.replace(/:(?:(?:head|tail):\d+|\d+(?:-\d+)?)$/, '') : file
}

// This is the provider observation scope only. Rust still validates the full
// selector, canonical workspace boundary and content-bound cursor on every read.
function queryRead(steps: unknown[]): Record<string, unknown> | undefined {
  for (let index = steps.length - 1; index >= 0; index--) {
    const step = steps[index] as { op?: string; args?: unknown } | undefined
    if (!step?.op) return
    if (TRANSFORM_OPS.has(step.op) && step.op !== 'stagedEdits') continue
    if (step.op !== 'read') return
    if (step.args == null) return {}
    if (typeof step.args !== 'object' || Array.isArray(step.args)) return
    return step.args as Record<string, unknown>
  }
}

function insideWorkspace(root: string, file: string) {
  const relative = path.relative(root, file)
  return relative !== '..' && !relative.startsWith('..' + path.sep) && !path.isAbsolute(relative)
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

export async function runRequest(...args: Parameters<typeof requestCore>) {
  const [, request, exec] = args
  const response = await requestCore(...args)
  // Diagnostics run outside provider write locks, on the committed snapshots.
  // A failing optional linter must never turn a committed edit into a retry.
  if (exec?.projectDiagnostics) await exec.projectDiagnostics(request, response, exec)
  return response
}

async function requestCore(
  sidecar: Sidecar,
  input: Record<string, unknown>,
  exec?: ForgeExec,
  ledgerServices: DshLedgerServices = {},
  getHostService?: (name: string) => unknown,
) {
  const root = await resolveWorkdir(exec)
  const request: Record<string, unknown> = { ...input, root }
  const refs = revisionRefs(exec?.agent, root)
  if (request.method === 'query' && Array.isArray(request.steps)) {
    request.steps = request.steps.map(step => {
      const args = step?.args
      if (!args || typeof args !== 'object' || Array.isArray(args)) return step
      let nextArgs: Record<string, unknown> = args
      // Match Rust split_target: if `path#symbol` names an existing file inside
      // the workspace (e.g. `notes#1.md`), keep it as a literal path.
      if (step.op === 'read' && Array.isArray(args.files)) {
        let changed = false
        const files = args.files.map((entry: unknown) => {
          if (!entry || typeof entry !== 'object' || Array.isArray(entry)) return entry
          const sel = entry as Record<string, unknown>
          if (typeof sel.path !== 'string' || typeof sel.symbol !== 'string' || sel.startLine !== undefined || sel.endLine !== undefined) return entry
          const combined = `${sel.path}#${sel.symbol}`
          const full = providerPath(root, combined)
          if (insideWorkspace(root, full) && statSync(full, { throwIfNoEntry: false })?.isFile()) {
            changed = true
            return { path: combined }
          }
          return entry
        })
        if (changed) nextArgs = { ...nextArgs, files }
      }
      if (['read', 'stageEdit'].includes(step?.op) && typeof nextArgs.revision === 'string') {
        const file = nextArgs.path ?? (typeof nextArgs.target === 'string' ? sourcePath(root, nextArgs.target, true) : undefined)
        nextArgs = { ...nextArgs, revision: refs.resolve(file, nextArgs.revision) }
      }
      return nextArgs === args ? step : { ...step, args: nextArgs }
    })
  }
  if (request.method === 'fileops' || request.method === 'edit') {
    if (request.revision !== undefined) request.revision = refs.resolve(request.path, request.revision)
    if (request.destinationRevision !== undefined) request.destinationRevision = refs.resolve(request.destination, request.destinationRevision)
    if (Array.isArray(request.files)) request.files = request.files.map(file => typeof file?.revision === 'string'
      ? { ...file, revision: refs.resolve(file.path, file.revision) } : file)
  }
  normalizeRollbackRequest(request)
  const querySteps = request.method === 'query' && Array.isArray(request.steps) ? request.steps : []
  // Reject invalid scopes before preparing a Git snapshot, looking up read
  // continuations or acquiring observations. Rust checks the same contract.
  for (const [index, step] of querySteps.entries()) {
    const op = step?.op
    const args = step?.args ?? {}
    if (op === 'read' && (Object.hasOwn(args, 'files') || Object.hasOwn(args, 'cursor'))
        && (Object.hasOwn(args, 'offset') || Object.hasOwn(args, 'limit'))) {
      throw new Error('EPARAM: offset/limit apply to single reads. Use read(["a.ts:50","b.ts:1-20"]) or read(cursor="...") alone.')
    }
    if (!index || TRANSFORM_OPS.has(op) || (index === 1 && querySteps[0]?.op === 'graph' && GRAPH_OPS.has(op))) continue
    if (op === 'stageEdit' && (!Object.hasOwn(args, 'path') || querySteps[index - 1]?.op === 'stageEdit')) continue
    if (['read', 'outline', 'unit'].includes(op)
        && !['path', 'target', 'files', 'cursor'].some(key => Object.hasOwn(args, key))) continue
    const hint = op === 'search' ? 'Scope one search with search("needle", glob="src/*.ts") or search("needle", path="src").'
      : op === 'read' ? 'Batch independent selections with read(["a.ts:1-20","b.ts#render"]) or inherit paths with read(limit=10).'
        : 'Run independent sources separately. Only read(), outline() and unit() inherit paths.'
    throw new Error(`EPARAM: steps[${index}] ${op} would discard the previous scope. ${hint}`)
  }
  const queryNeedsLedgerIdentity = querySteps.some(step => {
    if (!step || typeof step !== 'object') return false
    const object = step as Record<string, unknown>
    if (object.op === 'history') return true
    if (object.op !== 'diff' || !object.args || typeof object.args !== 'object') return false
    const target = (object.args as Record<string, unknown>).target
    return diffTarget(target) === 'ledger'
  })
  const queryStagesEdit = querySteps.some(step => step && typeof step === 'object'
    && (step as Record<string, unknown>).op === 'stageEdit')
  if (request.method === 'project') {
    const identity = dshAgentIdentity(exec?.agent)
    if (!identity) throw new Error('forge_project requires an active DSH Agent session')
    request.rootSessionId = identity.rootSessionId
    if (isProjectWrite(request.action)) {
      request.dsh = { sessionId: identity.sessionId, agentId: identity.agentId, agentName: identity.agentName, rootSessionId: identity.rootSessionId }
    }
  }
  if (request.method === 'history' || request.method === 'rollback' || queryNeedsLedgerIdentity) {
    const identity = dshAgentIdentity(exec?.agent)
    if (!identity) throw new Error('an active DSH Agent session is required for ledger history and rollback')
    request.rootSessionId = identity.rootSessionId
  }
  if (request.method === 'query' && Array.isArray(request.steps)) {
    const prepared: unknown[] = []
    for (const [stepIndex, step] of request.steps.entries()) {
      if (!step || typeof step !== 'object' || Array.isArray(step)) {
        prepared.push(step)
        continue
      }
      const object = step as Record<string, unknown>
      if (object.op !== 'diff' || !object.args || typeof object.args !== 'object' || Array.isArray(object.args)) {
        prepared.push(step)
        continue
      }
      const args = object.args as Record<string, unknown>
      if (Object.hasOwn(args, '_dshGitDiff')) throw new Error('q.diff contains a reserved host snapshot field')
      const target = diffTarget(args.target)
      if (target === 'ledger') {
        prepared.push(step)
        continue
      }
      const snapshot = await prepareQueryGitDiff(root, args, stepIndex, exec, getHostService)
      prepared.push({ ...object, args: { ...args, target, _dshGitDiff: snapshot } })
    }
    request.steps = prepared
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
  const hasReason = typeof request.reason === 'string' && request.reason.trim().length > 0
  const hasCapsuleId = typeof request.capsuleId === 'string' && request.capsuleId.trim().length > 0
  const hasTicket = typeof request.ticket === 'string' && request.ticket.trim().length > 0
  const stageEditCapsule = request.method === 'edit' && request.dryRun !== true
    && !hasReason && !hasCapsuleId && !hasTicket
  const ledgerMutation = request.method === 'edit' && !stageEditCapsule && request.dryRun !== true
    || request.method === 'fileops' && ['copy', 'create', 'remove', 'move', 'copy_code', 'move_code'].includes(String(request.action))
    || request.method === 'rollback' && request.dryRun === false
  const ticketPreview = request.method === 'edit' && request.dryRun === true && typeof request.ticket === 'string'
  if (ledgerMutation || ticketPreview || stageEditCapsule) {
    const author = resolveLedgerAuthor(exec, request.teamTaskId, ledgerServices)
    request.actor = author.actor
    if (author.dsh) request.dsh = author.dsh
    else delete request.dsh
  }
  if (queryStagesEdit) {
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
  if (queryStagesEdit) {
    const response = await run()
    const plan = response.value.plan
    const sources = response.value.sources
    const preview = Array.isArray(sources) ? sources.find(source => source?.op === 'stageEdit') : undefined
    const checks = plan ? response.value.checks : preview?.revisions?.map((item: Record<string, unknown>) => ({ path: item.path, sha256: item.revision }))
    if (!checks && !plan) return response
    if (!Array.isArray(checks) || !checks.length || checks.some(check => typeof check?.path !== 'string' || typeof check?.sha256 !== 'string')) {
      throw new Error('forge-core returned invalid query edit targets')
    }
    const files = checks.map(check => providerPath(root, check.path))
    // Publish observations only for versions verified by Rust, including targets
    // discovered by a node query. The writer checks the hashes again under lock.
    await observedRead(exec, files, async () => {
      const checked = await sidecar.run({ method: 'guard', root, checks: checks.map((check, i) => ({ ...check, path: files[i] })) }, exec?.signal)
      if (checked.value.ok !== true) throw new Error('query source changed before write-intent; rerun the query')
    })
    if (!plan) return response
    if (!hasReason || typeof plan !== 'string') throw new Error('query commit requires an explicit reason and a valid plan')
    return withNativeWrite(exec, files, () => {
      const current = resolveLedgerAuthor(exec, teamTaskId, ledgerServices)
      if (current.actor !== initialActor) throw new Error('DSH Agent identity changed before the Forge write')
      return sidecar.run({ method: 'queryCommit', root, plan, actor: current.actor, dsh: current.dsh }, exec?.signal)
    })
  }
  if (stageEditCapsule) {
    if (typeof request.pattern === 'string') {
      const targets = await sidecar.run({ ...request, method: 'replaceTargets' }, exec?.signal)
      if (!Array.isArray(targets.value.files) || targets.value.files.some(file => typeof file !== 'string')) {
        throw new Error('forge-core returned invalid replacement preview targets')
      }
      const files = (targets.value.files as string[]).map(file => providerPath(root, file))
      return observedRead(exec, files, run)
    }
    const files = Array.isArray(request.files)
      ? request.files.map(file => file?.path).filter((file): file is string => typeof file === 'string')
      : typeof request.path === 'string' ? [request.path] : []
    return observedRead(exec, files, run)
  }
  const read = request.method === 'read' ? request : queryRead(querySteps)
  if (read) {
    const continuations = readContinuations.get(sidecar) ?? new Map<string, ReadContinuation>()
    readContinuations.set(sidecar, continuations)
    for (const [cursor, state] of continuations) if (state.expires <= Date.now()) continuations.delete(cursor)
    const cursor = typeof read.cursor === 'string' ? read.cursor : undefined
    const prior = cursor ? continuations.get(cursor) : undefined
    if (cursor && (!prior || prior.root !== root)) {
      throw new Error('ECURSOR: read cursor consumed, expired or workspace changed. Restart the original batch, e.g. read(["a.ts:1-20"]).')
    }
    const files = prior?.files ?? (Array.isArray(read.files)
      ? read.files.slice(0, 20).flatMap(file => typeof file?.path === 'string' ? [providerPath(root, file.path.trim())] : [])
      : typeof read.target === 'string' ? [sourcePath(root, read.target, true)]
        : typeof read.path === 'string' ? [sourcePath(root, read.path, false)] : [])
    if (request.method === 'query' && files.some(file => !insideWorkspace(root, file))) {
      throw new Error('EPARAM: q.read must name a file inside the workspace')
    }
    if (!files.length && querySteps.length > 1) {
      // Fanout paths are known only after Rust has executed the pipeline.
      // Check exact revisions between provider observations. Projected rows
      // without a path or revision cannot grant a later write-intent.
      const result = await run()
      if (!exec?.beginNativeRead || !Array.isArray(result.value.items)) return result
      const revisions = new Map<string, string>()
      for (const row of result.value.items) {
        if (row?.error || typeof row?.path !== 'string' || typeof row?.revision !== 'string') continue
        const file = providerPath(root, row.path)
        if (!insideWorkspace(root, file)) throw new Error('query read returned a path outside the workspace')
        revisions.set(file, row.revision)
      }
      if (revisions.size) {
        const checks = [...revisions].map(([path, sha256]) => ({ path, sha256 }))
        await observedRead(exec, [...revisions.keys()], async () => {
          const checked = await sidecar.run({ method: 'guard', root, checks }, exec.signal)
          if (checked.value.ok !== true) throw new Error('query read changed before host observation. Retry the query')
        })
      }
      return result
    }
    const observations = exec?.beginNativeRead
      ? await Promise.all([...new Set(files)].map(file => exec.beginNativeRead!(file))) : []
    const response = await run()
    if (cursor) continuations.delete(cursor)
    const source = Array.isArray(response.value.sources)
      ? [...response.value.sources].reverse().find(item => item?.op === 'read') : undefined
    const nextCursor = response.value.nextCursor ?? source?.nextCursor
    if (typeof nextCursor === 'string') {
      continuations.set(nextCursor, { root, files, expires: Date.now() + 30 * 60_000 })
      if (continuations.size > 128) continuations.delete(continuations.keys().next().value!)
    }
    const successful = Array.isArray(source?.deliveredIndexes)
      ? new Set(source.deliveredIndexes.map((index: number) => files[index]))
      : Array.isArray(read.files) || cursor
        ? new Set((Array.isArray(response.value.items) ? response.value.items : [])
          .filter(item => item && typeof item === 'object' && !item.error && typeof item.path === 'string')
          .map(item => providerPath(root, item.path))) : undefined
    await Promise.all(observations.filter(observation => !successful || successful.has(providerPath(root, observation.path)))
      .map(observation => observation.finish()))
    return response
  }
  let writes: string[] | undefined
  if (request.method === 'edit') {
    if (typeof request.pattern === 'string') {
      const targetRequest = { ...request, method: 'replaceTargets' }
      const targets = await sidecar.run(targetRequest, exec?.signal)
      writes = (targets.value.files as string[]).map(file => providerPath(root, file))
      request.expectedPlan = targets.value.planRevision
      if (request.dryRun === true) return observedRead(exec, writes, run)
      // The first scan discovers targets; the observed scan pins their provider
      // versions before write-intent. The engine rechecks the same plan in locks.
      await observedRead(exec, writes, () => sidecar.run({ ...targetRequest, expectedPlan: request.expectedPlan }, exec?.signal))
    } else if (typeof request.ticket === 'string') {
      const targets = await sidecar.run({ method: 'writeTargets', root, ticket: request.ticket }, exec?.signal)
      writes = (targets.value.files as string[]).map(file => providerPath(root, file))
    } else if (typeof request.capsuleId === 'string') {
      const targets = await sidecar.run({
        method: 'editCapsuleTargets', root, capsuleId: request.capsuleId,
        actor: request.actor, ...(request.dsh !== undefined ? { dsh: request.dsh } : {}),
      }, exec?.signal)
      if (!Array.isArray(targets.value.files) || targets.value.files.some(file => typeof file !== 'string')) {
        throw new Error('forge-core returned invalid edit capsule targets')
      }
      writes = (targets.value.files as string[]).map(file => providerPath(root, file))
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
