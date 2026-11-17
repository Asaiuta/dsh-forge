/** Resolve native targets and keep host observations/locks around the real RPC. */
import path from 'node:path'
import { existsSync } from 'node:fs'
import { resolveWorkdir, withNativeWrite, type ForgeExec } from './exec.ts'
import type { Sidecar } from './sidecar.ts'

type ReadContinuation = { root: string; files: string[]; expires: number }
const readContinuations = new WeakMap<Sidecar, Map<string, ReadContinuation>>()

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

export async function runRequest(sidecar: Sidecar, input: Record<string, unknown>, exec?: ForgeExec) {
  const root = await resolveWorkdir(exec)
  const request: Record<string, unknown> = { ...input, root }
  for (const key of ['path', 'destination']) {
    if (typeof request[key] === 'string') request[key] = path.resolve(root, request[key])
  }
  if (Array.isArray(request.files)) request.files = request.files.map(file => {
    if (typeof file === 'string') return path.resolve(root, file)
    if (file && typeof file === 'object' && typeof file.path === 'string') return { ...file, path: path.resolve(root, file.path) }
    return file
  })
  const run = () => sidecar.run(request, exec?.signal)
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
    const sources = typeof request.path === 'string' ? [request.path] : []
    if (request.action === 'stat') return observedRead(exec, sources, run)
    if (request.action === 'copy') {
      const destinations = typeof request.destination === 'string' ? [request.destination] : []
      return observedRead(exec, sources, () => withNativeWrite(exec, destinations, run))
    }
    writes = [request.path, request.action === 'move' ? request.destination : undefined]
      .filter((file): file is string => typeof file === 'string')
  } else if (request.method === 'rollback' && request.dryRun === false) {
    const plan = await sidecar.run({ ...request, dryRun: true }, exec?.signal)
    const items = plan.value.items as Array<{ file: string; action: string }>
    writes = items.filter(item => item.action !== 'skip').map(item => path.resolve(root, item.file))
    request.expectedPlan = plan.value.planRevision
    if (typeof request.revision === 'string') {
      request.revisionGuard = writes.map(file => ({ path: file, sha256: request.revision }))
      delete request.revision
    }
  }
  return writes === undefined ? run() : withNativeWrite(exec, writes, run)
}
