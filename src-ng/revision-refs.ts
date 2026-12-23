/** Short-lived model references. The sidecar always receives the full digest. */
import { randomBytes } from 'node:crypto'
import path from 'node:path'
import type { ForgeExec } from './exec.ts'

type Agent = NonNullable<ForgeExec['agent']>
type Entry = { file: string, digest: string, expires: number }
type Scope = { session: Agent['session'], id?: string, root: string, entries: Map<string, Entry> }
const scopes = new WeakMap<Agent, Scope>()
const TTL = 15 * 60_000
const LIMIT = 512
// Do not reuse handles across restarts, agent scopes, or eviction.
const prefix = 'r' + randomBytes(6).toString('base64url') + '.'
let serial = 0

export function forgetRevisions(agent: Agent): void { scopes.delete(agent) }

export function revisionRefs(agent: Agent | undefined, root: string, now = Date.now()) {
  const session = agent?.session
  const id = session?.header?.id
  const workspace = path.resolve(root)
  let scope = agent && scopes.get(agent)
  if (agent && session && (!scope || scope.session !== session || scope.id !== id || scope.root !== workspace)) {
    scope = { session, id, root: workspace, entries: new Map() }
    scopes.set(agent, scope)
  }
  const entries = agent && session ? scope?.entries : undefined
  if (entries) for (const [handle, entry] of entries) if (entry.expires <= now) entries.delete(handle)
  return {
    issue(file: string, digest: string): string {
      if (!entries || !file || !/^[a-f0-9]{64}$/.test(digest)) return digest
      const absolute = path.resolve(workspace, file)
      for (const [handle, entry] of entries) {
        if (entry.file === absolute && entry.digest === digest) {
          entry.expires = now + TTL
          entries.delete(handle)
          entries.set(handle, entry)
          return handle
        }
      }
      if (entries.size >= LIMIT) entries.delete(entries.keys().next().value!)
      const handle = prefix + (++serial).toString(36)
      entries.set(handle, { file: absolute, digest, expires: now + TTL })
      return handle
    },
    resolve(file: unknown, revision: unknown): unknown {
      if (typeof revision !== 'string' || !revision.startsWith('r')) return revision
      const entry = entries?.get(revision)
      if (!entry || typeof file !== 'string' || entry.file !== path.resolve(workspace, file)) {
        throw new Error('EREV: revision reference expired or belongs to another file, agent or workspace. Read the file again.')
      }
      return entry.digest
    },
  }
}
export type RevisionRefs = ReturnType<typeof revisionRefs>
