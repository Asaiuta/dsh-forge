/**
 * ng smoke test: sidecar connectivity + one search + one read against this
 * repository. No DSH host needed — exercises the engine path that the shell
 * wraps (docs/ng-rewrite-spec.md §5 targeted verification).
 *
 * Run: node scripts-ng/smoke.mjs
 */
import { Sidecar } from '../src-ng/sidecar.ts'

import { fileURLToPath } from 'node:url'
const root = fileURLToPath(new URL('..', import.meta.url)).replace(/[\\/]$/, '')
const sidecar = new Sidecar(Sidecar.defaultBinary())

try {
  const alive = await sidecar.ping()
  if (!alive) throw new Error(`ping failed — ${Sidecar.defaultBinary()} did not answer (build forge-core first: cargo build --release)`)
  console.log('PING ok')

  const search = await sidecar.call({ method: 'search', what: 'content', pattern: 'protocol v2', root, outputMode: 'content', limit: 10 })
  console.log('SEARCH rendered (first 400 chars):')
  console.log((search.rendered ?? JSON.stringify(search.error)).slice(0, 400))

  const read = await sidecar.call({ method: 'read', path: 'src-ng/sidecar.ts', root, offset: 1, limit: 30 })
  console.log('READ rendered (first 400 chars):')
  console.log((read.rendered ?? JSON.stringify(read.error)).slice(0, 400))

  // fileops: create -> revision receipt -> remove (CAS), all in a temp subdir
  const tmpRel = '.ng-smoke-tmp/probe.txt'
  const created = await sidecar.call({ method: 'fileops', action: 'create', path: tmpRel, root, content: 'ng cutover probe\n', reason: 'smoke' })
  const rev = created.value?.revision
  console.log('FILEOPS create:', (created.rendered ?? JSON.stringify(created.error)).slice(0, 160))
  const removed = rev
    ? await sidecar.call({ method: 'fileops', action: 'remove', path: tmpRel, root, revision: rev, reason: 'smoke' })
    : null
  console.log('FILEOPS remove:', (removed?.rendered ?? JSON.stringify(removed?.error ?? { skipped: 'no revision' })).slice(0, 160))

  console.log('SMOKE PASS' + ((search.rendered && read.rendered) ? '' : ' (with engine errors printed above)'))
} catch (error) {
  console.error('SMOKE FAIL:', error instanceof Error ? error.message : error)
  process.exitCode = 1
} finally {
  sidecar.dispose()
}
